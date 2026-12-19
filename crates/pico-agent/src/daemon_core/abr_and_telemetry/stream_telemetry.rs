use std::time::Instant;

use pico_ipc::control::{
    ActiveStreamingMode, DesktopDisplayStreamStatView, StreamingTelemetryView,
};

use crate::connection_slot::HmdLinkTelemetry;
use crate::daemon_core::{DaemonCore, STREAM_PUSH_STALE_WINDOW};
use crate::udp_probe::UdpProbeStatsUpdate;
use crate::wireless_stream::{
    CompletedOpenXrConsume, WirelessStreamTelemetryUpdate, codec_profile_display_name,
};

impl DaemonCore {
    pub fn apply_udp_probe_stats(&mut self, update: UdpProbeStatsUpdate) {
        let Some((first_or_toggled, should_eval_abr)) =
            self.authorized_session_mut().map(|session| {
                let first_or_toggled = session.wireless.streaming_telemetry.udp_probe_active
                    != update.active
                    || (update.active
                        && session.wireless.streaming_telemetry.udp_probe_rtt_us == 0);
                session.wireless.streaming_telemetry.udp_probe_rtt_us = update.rtt_us;
                session.wireless.streaming_telemetry.udp_probe_loss_ratio = update.loss_ratio;
                session.wireless.streaming_telemetry.udp_probe_active = update.active;
                session.wireless.abr_last_window_loss_ratio = if update.active {
                    update.window_loss_ratio
                } else {
                    0.0
                };
                let should_eval =
                    update.active && session.wireless.active_mode != ActiveStreamingMode::Idle;
                (first_or_toggled, should_eval)
            })
        else {
            return;
        };
        if should_eval_abr {
            self.evaluate_abr_from_transport(Some(update.rtt_us), update.window_loss_ratio);
        }
        self.push_streaming_telemetry();
        if first_or_toggled {
            self.publish_state_snapshot();
        }
    }

    pub fn apply_wireless_stream_telemetry(&mut self, update: WirelessStreamTelemetryUpdate) {
        let vr_target_fps = self.vr_encode_config.refresh_rate;
        let now = Instant::now();
        let active_mode = match self.authorized_session() {
            Some(s) => s.wireless.active_mode,
            None => return,
        };
        if active_mode != update.mode {
            return;
        }

        let snapshot_changed = match update.mode {
            ActiveStreamingMode::Desktop => {
                let (
                    target_did,
                    is_primary,
                    total_pushed,
                    active_tracks,
                    effective_target_kbps,
                    primary_target_fps,
                    last_hmd_fps,
                    abr_active,
                    abr_ceiling,
                ) = {
                    let Some(session) = self.authorized_session_mut() else {
                        return;
                    };
                    let target_did = update.display_id.clone().or_else(|| {
                        session
                            .wireless
                            .desktop_tracks
                            .first()
                            .map(|t| t.display_id.clone())
                    });
                    if let Some(ref did) = target_did {
                        let prev_pushed = session
                            .wireless
                            .desktop_track_pushed_frames
                            .insert(did.clone(), update.pushed_frame_count)
                            .unwrap_or(0);
                        if update.pushed_frame_count > prev_pushed && update.push_fps > 0.0 {
                            session
                                .wireless
                                .desktop_track_last_frame_at
                                .insert(did.clone(), now);
                            session.wireless.last_stream_frame_at = Some(now);
                        }
                        session
                            .wireless
                            .desktop_track_live_fps
                            .insert(did.clone(), update.push_fps.max(0.0));
                        if let Some(track) = session
                            .wireless
                            .desktop_tracks
                            .iter_mut()
                            .find(|t| t.display_id == *did)
                            && update.visible_width > 0
                            && update.visible_height > 0
                        {
                            track.visible_width = update.visible_width;
                            track.visible_height = update.visible_height;
                            track.coded_width = update.coded_width;
                            track.coded_height = update.coded_height;
                        }
                    }
                    let is_primary = session.wireless.desktop_tracks.len() <= 1
                        || target_did.as_deref()
                            == session
                                .wireless
                                .desktop_tracks
                                .first()
                                .map(|t| t.display_id.as_str());
                    let total_pushed: u64 = session
                        .wireless
                        .desktop_track_pushed_frames
                        .values()
                        .copied()
                        .sum::<u64>()
                        .max(update.pushed_frame_count);
                    let active_tracks = session
                        .wireless
                        .desktop_tracks
                        .len()
                        .max(1)
                        .min(u32::MAX as usize) as u32;
                    let effective_target_kbps = session.wireless.abr.target_kbps();
                    let primary_target_fps = session
                        .wireless
                        .desktop_tracks
                        .first()
                        .map_or(0, |t| t.frame_rate);
                    (
                        target_did,
                        is_primary,
                        total_pushed,
                        active_tracks,
                        effective_target_kbps,
                        primary_target_fps,
                        session.wireless.last_hmd_desktop_fps,
                        session.wireless.abr.is_active(),
                        session.wireless.abr.ceiling_kbps(),
                    )
                };
                let _ = target_did;
                let next_displays = self.build_desktop_display_stats(now);
                let Some(session) = self.authorized_session_mut() else {
                    return;
                };
                let st = &mut session.wireless.streaming_telemetry;
                let displays_structure_changed = st.desktop_displays.len() != next_displays.len()
                    || st
                        .desktop_displays
                        .iter()
                        .zip(&next_displays)
                        .any(|(a, b)| {
                            a.display_name != b.display_name
                                || a.width != b.width
                                || a.height != b.height
                                || a.fps != b.fps
                                || a.target_fps != b.target_fps
                        });
                let push_zeroed = is_primary && st.push_fps > 0.0 && update.push_fps <= 0.0;
                let changed = st.mode != update.mode
                    || st.active_video_tracks != active_tracks
                    || st.codec_name != update.codec_name
                    || st.pushed_frame_count == 0
                    || displays_structure_changed
                    || push_zeroed
                    || (is_primary
                        && (st.visible_width != update.visible_width
                            || st.visible_height != update.visible_height
                            || st.coded_width != update.coded_width
                            || st.coded_height != update.coded_height));
                st.mode = update.mode;
                st.encoder_backend = update.encoder_backend;
                st.codec_name = update.codec_name;
                st.active_video_tracks = active_tracks;
                st.target_fps = primary_target_fps;
                st.hmd_reported_fps = last_hmd_fps;
                st.target_bitrate_kbps = effective_target_kbps;
                st.abr_active = abr_active;
                st.abr_ceiling_bitrate_kbps = abr_ceiling;
                st.pushed_frame_count = total_pushed;
                st.desktop_displays = next_displays;
                if is_primary {
                    st.visible_width = update.visible_width;
                    st.visible_height = update.visible_height;
                    st.coded_width = update.coded_width;
                    st.coded_height = update.coded_height;
                    st.push_fps = update.push_fps.max(0.0);
                    st.push_bitrate_kbps = update.push_bitrate_kbps;
                }
                changed
            }
            ActiveStreamingMode::VrStereo | ActiveStreamingMode::Idle => {
                let Some(session) = self.authorized_session_mut() else {
                    return;
                };
                let prev_pushed = session.wireless.streaming_telemetry.pushed_frame_count;
                if update.pushed_frame_count > prev_pushed && update.push_fps > 0.0 {
                    session.wireless.last_stream_frame_at = Some(now);
                }
                let abr_target = session.wireless.abr.target_kbps();
                let abr_active = session.wireless.abr.is_active();
                let abr_ceiling = session.wireless.abr.ceiling_kbps();
                let st = &mut session.wireless.streaming_telemetry;
                let push_zeroed = st.push_fps > 0.0 && update.push_fps <= 0.0;
                let changed = st.mode != update.mode
                    || st.visible_width != update.visible_width
                    || st.visible_height != update.visible_height
                    || st.coded_width != update.coded_width
                    || st.coded_height != update.coded_height
                    || st.codec_name != update.codec_name
                    || st.pushed_frame_count == 0
                    || push_zeroed;
                st.mode = update.mode;
                st.encoder_backend = update.encoder_backend;
                st.codec_name = update.codec_name;
                st.visible_width = update.visible_width;
                st.visible_height = update.visible_height;
                st.coded_width = update.coded_width;
                st.coded_height = update.coded_height;
                st.active_video_tracks = update.active_video_tracks;
                st.push_fps = update.push_fps.max(0.0);
                st.target_fps = vr_target_fps;
                st.push_bitrate_kbps = update.push_bitrate_kbps;
                st.target_bitrate_kbps = abr_target;
                st.abr_active = abr_active;
                st.abr_ceiling_bitrate_kbps = abr_ceiling;
                st.pushed_frame_count = update.pushed_frame_count;
                st.desktop_displays.clear();
                changed
            }
        };
        self.apply_hmd_link_telemetry_to_view();
        self.push_streaming_telemetry();
        if snapshot_changed {
            self.publish_state_snapshot();
        }
    }

    pub fn complete_vr_openxr_consume(&mut self, done: CompletedOpenXrConsume) {
        for (sc_id, slot_idx) in done.in_flight_slots {
            let _ = self
                .openxr_registry
                .complete_consume(done.session_id, sc_id, slot_idx);
        }
    }

    pub(in crate::daemon_core) fn resolve_display_friendly_name(&self, display_id: &str) -> String {
        if let Some(session) = self.authorized_session() {
            if let Some(phys) = session
                .physical_displays
                .iter()
                .find(|d| d.display_id == display_id)
            {
                return phys.display_name.clone();
            }
            if let Some((idx, vdisp)) = session
                .virtual_displays
                .iter()
                .enumerate()
                .find(|(_, d)| d.display_id == display_id)
            {
                return session.virtual_display_name_for(&vdisp.display_id, idx);
            }
        }
        display_id.to_owned()
    }

    pub(in crate::daemon_core) fn current_hmd_link_telemetry(&self) -> Option<&HmdLinkTelemetry> {
        self.authorized_session().map(|s| &s.hmd_link_telemetry)
    }

    pub(in crate::daemon_core) fn apply_hmd_link_telemetry_to_view(&mut self) {
        let Some(session) = self.authorized_session_mut() else {
            return;
        };
        let link = &session.hmd_link_telemetry;
        let st = &mut session.wireless.streaming_telemetry;
        st.wired_bandwidth = link.wired_bandwidth.clone();
        st.wifi_band = link.wifi_band.clone();
        st.wifi_channel = link.wifi_channel.clone();
        st.wifi_link_speed = link.wifi_link_speed.clone();
        st.wifi_rssi_dbm = link.wifi_rssi_dbm;
        st.wifi_rssi_raw = link.wifi_rssi_raw.clone();
    }

    pub(in crate::daemon_core) fn build_desktop_display_stats(
        &self,
        now: Instant,
    ) -> Vec<DesktopDisplayStreamStatView> {
        let Some(session) = self.authorized_session() else {
            return Vec::new();
        };
        if session.wireless.active_mode != ActiveStreamingMode::Desktop {
            return Vec::new();
        }
        session
            .wireless
            .desktop_tracks
            .iter()
            .map(|t| {
                let stale = session
                    .wireless
                    .desktop_track_last_frame_at
                    .get(&t.display_id)
                    .is_some_and(|ts| {
                        now.saturating_duration_since(*ts) > STREAM_PUSH_STALE_WINDOW
                    });
                let fps = if stale {
                    0
                } else {
                    match session.wireless.desktop_track_live_fps.get(&t.display_id) {
                        Some(&v) => v.max(0.0).round() as u32,
                        None => t.frame_rate,
                    }
                };
                DesktopDisplayStreamStatView {
                    display_name: self.resolve_display_friendly_name(&t.display_id),
                    width: t.visible_width,
                    height: t.visible_height,
                    fps,
                    target_fps: t.frame_rate,
                }
            })
            .collect()
    }

    pub(in crate::daemon_core) fn build_streaming_telemetry_view(
        &self,
        now: Instant,
    ) -> StreamingTelemetryView {
        let Some(session) = self.authorized_session() else {
            return StreamingTelemetryView::default();
        };
        let mut st = session.wireless.streaming_telemetry.clone();
        if let Some(link) = self.current_hmd_link_telemetry() {
            st.wired_bandwidth = link.wired_bandwidth.clone();
            st.wifi_band = link.wifi_band.clone();
            st.wifi_channel = link.wifi_channel.clone();
            st.wifi_link_speed = link.wifi_link_speed.clone();
            st.wifi_rssi_dbm = link.wifi_rssi_dbm;
            st.wifi_rssi_raw = link.wifi_rssi_raw.clone();
        }

        match session.wireless.active_mode {
            ActiveStreamingMode::Desktop => {
                st.target_fps = session
                    .wireless
                    .desktop_tracks
                    .first()
                    .map_or(st.target_fps, |t| t.frame_rate);
                st.hmd_reported_fps = session.wireless.last_hmd_desktop_fps;
                st.desktop_displays = self.build_desktop_display_stats(now);
                let primary_stale = session
                    .wireless
                    .desktop_tracks
                    .first()
                    .and_then(|t| {
                        session
                            .wireless
                            .desktop_track_last_frame_at
                            .get(&t.display_id)
                    })
                    .or(session.wireless.last_stream_frame_at.as_ref())
                    .is_some_and(|ts| {
                        now.saturating_duration_since(*ts) > STREAM_PUSH_STALE_WINDOW
                    });
                if primary_stale {
                    st.push_fps = 0.0;
                    st.push_bitrate_kbps = 0;
                }
            }
            ActiveStreamingMode::VrStereo => {
                st.target_fps = self.vr_encode_config.refresh_rate;
                let stale = session
                    .wireless
                    .last_stream_frame_at
                    .is_some_and(|ts| now.saturating_duration_since(ts) > STREAM_PUSH_STALE_WINDOW);
                if stale {
                    st.push_fps = 0.0;
                    st.push_bitrate_kbps = 0;
                }
            }
            ActiveStreamingMode::Idle => {}
        }
        st
    }

    pub(in crate::daemon_core) fn sync_stale_stream_fps_and_push(&mut self) {
        if !self
            .authorized_session()
            .is_some_and(|s| s.wireless.active_mode != ActiveStreamingMode::Idle)
        {
            return;
        }
        let now = Instant::now();
        let live = self.build_streaming_telemetry_view(now);
        let decayed = self.authorized_session_mut().is_some_and(|session| {
            let is_decayed = (session.wireless.streaming_telemetry.push_fps > 0.0
                && live.push_fps == 0.0)
                || session
                    .wireless
                    .streaming_telemetry
                    .desktop_displays
                    .iter()
                    .zip(&live.desktop_displays)
                    .any(|(old, new)| old.fps != new.fps);
            if is_decayed {
                session.wireless.streaming_telemetry = live;
                let stale_ids: Vec<String> = session
                    .wireless
                    .desktop_tracks
                    .iter()
                    .filter(|t| {
                        session
                            .wireless
                            .desktop_track_last_frame_at
                            .get(&t.display_id)
                            .is_some_and(|ts| {
                                now.saturating_duration_since(*ts) > STREAM_PUSH_STALE_WINDOW
                            })
                    })
                    .map(|t| t.display_id.clone())
                    .collect();
                for did in stale_ids {
                    session.wireless.desktop_track_live_fps.insert(did, 0.0);
                }
            }
            is_decayed
        });
        if decayed {
            self.push_streaming_telemetry();
            self.publish_state_snapshot();
        }
    }

    pub(in crate::daemon_core) fn refresh_streaming_telemetry_metadata(&mut self) {
        let now = Instant::now();
        let desktop_displays = self.build_desktop_display_stats(now);
        let vr_cfg = self.vr_encode_config;
        let vr_resolved_codec = self.vr_resolved_codec;
        if let Some(session) = self.authorized_session_mut() {
            let active_mode = session.wireless.active_mode;
            let desktop_codec = session.wireless.desktop_codec;
            let active_video_tracks = session.wireless.desktop_tracks.len() as u32;
            let abr_target = session.wireless.abr.target_kbps();
            let abr_active = session.wireless.abr.is_active();
            let abr_ceiling = session.wireless.abr.ceiling_kbps();
            let hmd_fps = session.wireless.last_hmd_desktop_fps;
            let primary_track = session.wireless.desktop_tracks.first().cloned();

            let st = &mut session.wireless.streaming_telemetry;
            st.mode = active_mode;
            match active_mode {
                ActiveStreamingMode::Idle => {
                    *st = StreamingTelemetryView::default();
                }
                ActiveStreamingMode::Desktop => {
                    st.encoder_backend = "Vulkan Video".to_owned();
                    st.codec_name = codec_profile_display_name(desktop_codec).to_owned();
                    st.active_video_tracks = active_video_tracks;
                    st.target_bitrate_kbps = abr_target;
                    st.abr_active = abr_active;
                    st.abr_ceiling_bitrate_kbps = abr_ceiling;
                    st.hmd_reported_fps = hmd_fps;
                    if let Some(primary) = primary_track {
                        st.visible_width = primary.visible_width;
                        st.visible_height = primary.visible_height;
                        st.coded_width = primary.coded_width;
                        st.coded_height = primary.coded_height;
                        st.target_fps = primary.frame_rate;
                    }
                    st.desktop_displays = desktop_displays;
                }
                ActiveStreamingMode::VrStereo => {
                    let (cw, ch) = vr_cfg.coded_eye_extent();
                    st.encoder_backend = "Vulkan Video".to_owned();
                    st.codec_name = codec_profile_display_name(vr_resolved_codec).to_owned();
                    st.visible_width = vr_cfg.src_eye_width;
                    st.visible_height = vr_cfg.src_eye_height;
                    st.coded_width = cw;
                    st.coded_height = ch;
                    st.active_video_tracks = 2;
                    st.target_fps = vr_cfg.refresh_rate;
                    st.target_bitrate_kbps = abr_target;
                    st.abr_active = abr_active;
                    st.abr_ceiling_bitrate_kbps = abr_ceiling;
                    st.desktop_displays.clear();
                }
            }
        }
        self.apply_hmd_link_telemetry_to_view();
    }
}
