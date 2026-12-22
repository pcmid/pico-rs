use std::collections::BTreeSet;
use std::sync::Arc;

use pico_protocol::media::{align_hevc_dim_64, compute_desktop_bitrate_kbps};
use tokio::sync::mpsc;

use crate::daemon_core::DaemonCore;
use crate::desktop_capture::DesktopCaptureConfig;
use crate::protocol_session::ActiveTransportHandle;
use crate::video_encoder::VideoCodecProfile;
use crate::virtual_display::VirtualDisplayCaptureHandle;
use crate::wireless_stream::{
    DesktopFrameProviderFactory, DesktopStreamWorkerParams, DesktopWirelessWorker,
    DesktopWorkerCaptureSource, VrStereoWirelessWorker, VrStereoWorkerParams,
};

impl DaemonCore {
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

    pub(super) fn start_or_update_desktop_workers(&mut self) {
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
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        %err,
                        display_id = %track.display_id,
                        "skipping desktop wireless encoder thread (no available Vulkan GPU)"
                    );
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
                        target: super::LOG_TARGET,
                        display_id = %track.display_id,
                        %reason,
                        "skipping virtual display stream worker"
                    );
                    continue;
                }
            };
            let media_epoch = self.current_transport_media_epoch();
            let params = DesktopStreamWorkerParams {
                session_gen,
                media_epoch,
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
                        target: super::LOG_TARGET,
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
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        %err,
                        display_id = %track.display_id,
                        "failed to start desktop wireless GPU encoding stream thread"
                    );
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

    pub(super) fn start_vr_stereo_worker(&mut self) {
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
                tracing::warn!(
                    target: super::LOG_TARGET,
                    %err,
                    "skipping VR stereo wireless encoder thread (no available Vulkan GPU)"
                );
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
        let media_epoch = self.current_transport_media_epoch();
        let params = VrStereoWorkerParams {
            session_gen,
            media_epoch,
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
                    target: super::LOG_TARGET,
                    left_ch,
                    right_ch,
                    codec = ?resolved_codec,
                    "started VR stereo dual-channel GPU encoding stream thread"
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    %err,
                    "failed to start VR stereo dual-channel GPU encoding stream thread"
                );
            }
        }
    }

    pub(in crate::daemon_core) fn apply_live_desktop_resolution_resize(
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
}
