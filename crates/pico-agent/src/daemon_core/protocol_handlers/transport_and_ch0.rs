use std::time::{Duration, Instant};

use bytes::Bytes;
use pico_ipc::control::ActiveStreamingMode;
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, CMD_CONNECT_PEER_SERVICE, CMD_KEEP_ALIVE, CMD_PROCESS_SERVICE_REQUEST,
    Ch0Packet, SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_allocate_switch_channel_response, build_connect_peer_service_response,
    build_keep_alive_request, build_keep_alive_response, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::device::friendly_headset_name;
use pico_protocol::frame::{MuxFrame, Prc1Preamble};
use pico_protocol::media::is_idr_request_payload;
use pico_protocol::messages::{
    ClockSyncRequest, ClockSyncResponse, ConnectPeerServiceRequest, ConnectPeerServiceResponse,
    DEFAULT_SERVICE_VERSION, KeepAliveMessage, PicoConnectState,
    RESULT_CODE_INIT_CONNECT_PERMISSION, ResetConnectPermissionEvent, RpcResult,
};
use prost::Message;

use crate::abr::AbrSignalSample;
use crate::channel_table::{ChannelRoute, MediaChannelRole};
use crate::connection_slot::{ConnId, ConnectionSlot};
use crate::daemon_core::DaemonCore;
use crate::protocol_session::{
    ActiveTransportHandle, TransportInboundEvent, build_host_device_info, build_host_service_info,
};

impl DaemonCore {
    pub fn handle_transport_event(&mut self, event: TransportInboundEvent) {
        match event {
            TransportInboundEvent::Frame { conn_id, frame } => {
                if self.connection.conn_id() != Some(conn_id) {
                    return;
                }
                let now = Instant::now();
                self.last_inbound_activity_at = Some(now);
                if let Some(transport) = self.active_transport.as_mut()
                    && transport.conn_id == conn_id
                {
                    transport.last_inbound_at = now;
                }
                self.handle_mux_frame(conn_id, frame);
            }
            TransportInboundEvent::Closed { conn_id, reason } => {
                tracing::debug!(
                    target: super::LOG_TARGET,
                    ?conn_id,
                    %reason,
                    "underlying TCP connection closed"
                );
                if self.connection.conn_id() == Some(conn_id) {
                    self.teardown_closed_transport(conn_id, &reason);
                }
            }
            TransportInboundEvent::ClockSyncSent {
                conn_id,
                seq,
                sent_at,
                t1_mono_us,
            } => {
                if self.connection.conn_id() == Some(conn_id) {
                    self.clock_sync
                        .update_sent_timestamps(seq, sent_at, t1_mono_us);
                }
            }
            TransportInboundEvent::KeepAliveTick { conn_id } => {
                if self.connection.conn_id() != Some(conn_id) {
                    return;
                }
                let last_inbound = self
                    .active_transport
                    .as_ref()
                    .filter(|t| t.conn_id == conn_id)
                    .map(|t| t.last_inbound_at)
                    .or(self.last_inbound_activity_at);
                if let Some(last_at) = last_inbound {
                    let silent_for = last_at.elapsed();
                    if silent_for >= self.session_inbound_timeout {
                        let reason = format!(
                            "headset session inbound timeout after {}ms without inbound frames (limit {}ms)",
                            silent_for.as_millis(),
                            self.session_inbound_timeout.as_millis()
                        );
                        tracing::warn!(
                            target: super::LOG_TARGET,
                            ?conn_id,
                            silent_ms = silent_for.as_millis() as u64,
                            timeout_ms = self.session_inbound_timeout.as_millis() as u64,
                            "disconnecting unresponsive half-open headset TCP session"
                        );
                        self.teardown_closed_transport(conn_id, &reason);
                        return;
                    }
                }
                self.collect_retiring_workers();
                self.check_pch_handover_timeout();
                self.send_ch0_keepalive_and_clock_sync();
                let queue_snap = self
                    .active_transport
                    .as_ref()
                    .map_or_default(ActiveTransportHandle::snapshot_send_queue);
                let maybe_abr_sample = self.authorized_session_mut().and_then(|session| {
                    if session.wireless.active_mode == ActiveStreamingMode::Idle {
                        return None;
                    }
                    let dropped_delta = queue_snap
                        .total_dropped_frames
                        .saturating_sub(session.wireless.abr_last_dropped_frames);
                    session.wireless.abr_last_dropped_frames = queue_snap.total_dropped_frames;
                    if !session.wireless.streaming_telemetry.udp_probe_active
                        || dropped_delta > 0
                        || queue_snap.depth > 0
                        || queue_snap.max_wait_ms > 0
                    {
                        let now_ms = MonotonicNs::now_non_negative_us() / 1_000;
                        Some(AbrSignalSample {
                            now_ms,
                            rtt_us: None,
                            window_loss_ratio: session.wireless.abr_last_window_loss_ratio,
                            queue_depth: queue_snap.depth,
                            queue_capacity: queue_snap.capacity,
                            queue_dropped_delta: dropped_delta,
                            queue_wait_ms: queue_snap.max_wait_ms,
                        })
                    } else {
                        None
                    }
                });
                if let Some(sample) = maybe_abr_sample {
                    let _ = self.evaluate_abr_with_sample(sample);
                }
                self.maybe_send_auto_rate_panel();
                self.sync_stale_stream_fps_and_push();
                self.push_tracking_telemetry();
            }
        }
    }

    fn handle_mux_frame(&mut self, conn_id: ConnId, frame: MuxFrame) {
        match self.channel_table.classify(frame.channel) {
            ChannelRoute::DropUnregistered => {
                self.security_stats.dropped_unregistered_frames = self
                    .security_stats
                    .dropped_unregistered_frames
                    .saturating_add(1);
                tracing::warn!(
                    target: super::LOG_TARGET,
                    channel = frame.channel,
                    len = frame.payload.len(),
                    "dropped data frame on unregistered channel or before Ch0 handshake completed"
                );
            }
            ChannelRoute::Preamble => match Prc1Preamble::decode_from_mux(&frame) {
                Ok(prc1) => {
                    let is_resuming = self.last_prc1_token == Some(prc1.token);
                    self.last_prc1_token = Some(prc1.token);
                    self.security_stats.prc1_reconnects =
                        self.security_stats.prc1_reconnects.saturating_add(1);
                    if let Some(transport) = self.active_transport.as_mut() {
                        transport.prc1_token = prc1.token;
                    }
                    tracing::info!(
                        target: super::LOG_TARGET,
                        ?conn_id,
                        resuming = is_resuming,
                        "recognized 17-byte PRC1 reconnect preamble"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        target: super::LOG_TARGET,
                        ?err,
                        "received invalid PRC1 preamble; ignoring"
                    );
                }
            },
            ChannelRoute::Ch0Control => {
                self.handle_ch0_payload(conn_id, &frame.payload);
            }
            ChannelRoute::PicoConnectControl => {
                self.handle_ch1_payload(conn_id, &frame.payload);
            }
            ChannelRoute::ReservedPeerOwned => {
                tracing::trace!(
                    target: super::LOG_TARGET,
                    channel = frame.channel,
                    "ignoring peer-reserved channel (PDC) frame"
                );
            }
            ChannelRoute::AuthorizedMedia(role) => {
                self.handle_media_frame(role, &frame.payload);
            }
        }
    }

    fn handle_media_frame(&mut self, role: MediaChannelRole, payload: &[u8]) {
        let Some(session_gen) = self.active_authorized_session_gen() else {
            return;
        };
        match role {
            MediaChannelRole::HeadsetMicInbound => {
                if let Err(err) = self
                    .audio_bridge
                    .ingest_headset_mic_pcm(session_gen, payload)
                {
                    tracing::debug!(
                        target: super::LOG_TARGET,
                        ?err,
                        len = payload.len(),
                        "dropped misaligned headset microphone inbound PCM frame"
                    );
                }
            }
            MediaChannelRole::TrackingStream => {
                let (outcome, should_push) = {
                    let ConnectionSlot::Authorized { session, .. } = &mut self.connection else {
                        return;
                    };
                    let outcome = session.tracking_ingestor.ingest_raw_control_payload(
                        session_gen,
                        payload,
                        &self.clock_sync,
                        &self.shm_writer,
                    );
                    let should_push = outcome.optical_updated
                        || (outcome.pose_published
                            && session
                                .wireless
                                .last_tracking_push_at
                                .is_none_or(|t| t.elapsed() >= Duration::from_millis(100)));
                    if should_push {
                        session.wireless.last_tracking_push_at = Some(Instant::now());
                    }
                    (outcome, should_push)
                };
                if let Some(period_ns) = outcome.display_period_updated_ns {
                    self.display_period_ns = period_ns as i64;
                }
                if should_push {
                    self.push_tracking_telemetry();
                }
            }
            MediaChannelRole::VideoFeedback(track_idx) => {
                if is_idr_request_payload(payload)
                    && let Some(session) = self.authorized_session()
                {
                    if session.wireless.active_mode == ActiveStreamingMode::Desktop
                        && let Some(track) = session.wireless.desktop_tracks.get(track_idx as usize)
                        && let Some(worker) =
                            session.wireless.desktop_workers.get(&track.display_id)
                    {
                        tracing::debug!(
                            target: super::LOG_TARGET,
                            track_idx,
                            display_id = %track.display_id,
                            "received desktop video reverse 0xbd 0x01 on-demand IDR request"
                        );
                        if let Some(hmd_ch) = track.hmd_video_channel
                            && let Some(transport) = &self.active_transport
                        {
                            transport.mark_video_channel_awaiting_idr(hmd_ch);
                        }
                        worker.request_idr();
                    }
                    if let Some(worker) = &session.wireless.vr_worker {
                        tracing::debug!(
                            target: super::LOG_TARGET,
                            track_idx,
                            "received VR stereo reverse 0xbd 0x01 on-demand IDR request"
                        );
                        if let Some(transport) = &self.active_transport {
                            if let Some(left_ch) = session.wireless.hmd_vr_left_channel {
                                transport.mark_video_channel_awaiting_idr(left_ch);
                            }
                            if let Some(right_ch) = session.wireless.hmd_vr_right_channel {
                                transport.mark_video_channel_awaiting_idr(right_ch);
                            }
                        }
                        worker.request_eye_idr(track_idx);
                    }
                }
            }
            MediaChannelRole::VideoStream => {}
        }
    }

    fn handle_ch0_payload(&mut self, conn_id: ConnId, raw: &[u8]) {
        let Ok(packet) = Ch0Packet::decode(raw) else {
            tracing::warn!(
                target: super::LOG_TARGET,
                len = raw.len(),
                "failed to decode Ch0 control packet"
            );
            return;
        };
        match packet {
            Ch0Packet::Request { cmd, seq, payload } => match cmd {
                CMD_KEEP_ALIVE => {
                    let conn_str = self
                        .active_transport
                        .as_ref()
                        .and_then(|t| t.connection_id.clone())
                        .unwrap_or_default();
                    let resp = KeepAliveMessage {
                        timestamp_ms: WallUnixMs::now().as_ms(),
                        service_id: self.service_id.clone(),
                        connection_id: conn_str,
                        service_version: DEFAULT_SERVICE_VERSION.to_owned(),
                    };
                    self.send_ch0_packet(&build_keep_alive_response(seq, &resp));
                }
                CMD_CLOCK_SYNC => {
                    if let Ok(req) = ClockSyncRequest::decode(payload.as_ref()) {
                        let t2 = MonotonicNs::now_non_negative_us();
                        if let Some(transport) = &self.active_transport {
                            let _ = transport.try_send_clock_sync_response(
                                seq,
                                req.seq,
                                req.client_send_us,
                                t2,
                            );
                        }
                    }
                }
                CMD_CONNECT_PEER_SERVICE => {
                    if let Ok(req) = ConnectPeerServiceRequest::decode(payload.as_ref()) {
                        let cid = req.connection_id.clone();
                        let peer_service_id = req
                            .service_info
                            .as_ref()
                            .map(|s| s.service_id.trim())
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let peer_device_id = req
                            .device_info
                            .as_ref()
                            .map(|d| d.device_id.trim())
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let mapped_name = req
                            .device_info
                            .as_ref()
                            .map(|d| d.device_name.trim())
                            .filter(|n| !n.is_empty())
                            .map(friendly_headset_name);
                        let peer_ip = self
                            .active_transport
                            .as_ref()
                            .map(|t| t.peer_addr.ip().to_string())
                            .or_else(|| self.connection.peer_ip().map(str::to_owned))
                            .unwrap_or_default();

                        if let Some(transport) = self.active_transport.as_mut() {
                            transport.connection_id = Some(cid.clone());
                            if peer_service_id.is_some() {
                                transport.peer_service_id = peer_service_id.clone();
                            }
                            if peer_device_id.is_some() {
                                transport.peer_device_id = peer_device_id;
                            }
                            if mapped_name.is_some() {
                                transport.peer_hmd_name = mapped_name.clone();
                            }
                            transport.ch0_connect_peer_done = true;
                        }

                        if let Some(ref friendly) = mapped_name
                            && self.backfill_discovered_headset_name(
                                peer_service_id.as_deref(),
                                &peer_ip,
                                friendly,
                            )
                        {
                            self.publish_state_snapshot();
                        }

                        let resp = ConnectPeerServiceResponse {
                            result: Some(RpcResult::success()),
                            device_info: Some(build_host_device_info(&self.service_id)),
                            service_info: Some(build_host_service_info(&self.service_id)),
                            connection_id: cid,
                            session_token: req.session_token,
                        };
                        self.send_ch0_packet(&build_connect_peer_service_response(seq, &resp));

                        let alloc_seq = self.next_ch0_seq();
                        if let Some(transport) = self.active_transport.as_mut() {
                            transport.pending_alloc_pico_connect_seq = Some(alloc_seq);
                        }
                        self.send_ch0_packet(&build_allocate_switch_channel_request(
                            alloc_seq,
                            SWITCH_NAME_PICO_CONNECT,
                            1,
                        ));
                    }
                }
                CMD_PROCESS_SERVICE_REQUEST => {
                    if let Ok(alloc) = decode_allocate_switch_channel(payload.as_ref()) {
                        if let Ok(ch_u8) = u8::try_from(alloc.channel_id)
                            && let Err(err) = self
                                .channel_table
                                .register_named_switch_channel(&alloc.service_name, ch_u8)
                        {
                            tracing::warn!(
                                target: super::LOG_TARGET,
                                ?err,
                                service = %alloc.service_name,
                                channel = ch_u8,
                                "failed to register peer named switch channel"
                            );
                        }
                        self.send_ch0_packet(&build_allocate_switch_channel_response(seq));
                        self.maybe_enter_ch1_idle(conn_id);
                    }
                }
                other => {
                    tracing::trace!(
                        target: super::LOG_TARGET,
                        cmd = other,
                        seq,
                        "ignoring unhandled Ch0 request"
                    );
                }
            },
            Ch0Packet::Response {
                seq,
                error_code,
                payload,
            } => {
                if error_code == 0 {
                    let matched_alloc = self.active_transport.as_mut().is_some_and(|t| {
                        if t.pending_alloc_pico_connect_seq == Some(seq) {
                            t.pending_alloc_pico_connect_seq = None;
                            true
                        } else {
                            false
                        }
                    });
                    if matched_alloc {
                        if !self.channel_table.is_ch0_handshake_complete()
                            && let Err(err) = self
                                .channel_table
                                .register_named_switch_channel(SWITCH_NAME_PICO_CONNECT, 1)
                        {
                            tracing::warn!(
                                target: super::LOG_TARGET,
                                ?err,
                                "failed to register local PICOConnect channel"
                            );
                        }
                        self.maybe_enter_ch1_idle(conn_id);
                        return;
                    }
                }
                if error_code == 0
                    && let Ok(cs_resp) = ClockSyncResponse::decode(payload.as_ref())
                    && cs_resp.server_recv_us > 0
                    && let Some(meas) = self.clock_sync.complete_inbound(
                        seq,
                        cs_resp.client_send_us,
                        cs_resp.server_recv_us,
                        cs_resp.server_send_us,
                    )
                {
                    self.shm_writer.update_link_telemetry(
                        meas.aligned_offset_ns,
                        meas.rtt_us,
                        self.display_period_ns as u64,
                    );
                    self.push_tracking_telemetry();
                }
            }
            Ch0Packet::Notify { cmd, .. } => {
                tracing::trace!(target: super::LOG_TARGET, cmd, "received Ch0 notify");
            }
        }
    }

    fn maybe_enter_ch1_idle(&mut self, conn_id: ConnId) {
        if self.channel_table.is_ch0_handshake_complete()
            && matches!(self.connection, ConnectionSlot::HandshakingCh0 { .. })
        {
            let peer_ip = self.connection.peer_ip().unwrap_or_default().to_owned();
            self.replace_connection(ConnectionSlot::Ch1Idle {
                conn_id,
                peer_ip,
                pre_verified: None,
            });
            self.send_ch1_envelope(&Ch1EventEnvelope::PreAuth(
                PreAuthCh1Event::ResetConnectPermission(ResetConnectPermissionEvent {
                    reason: Some(RpcResult::new(
                        RESULT_CODE_INIT_CONNECT_PERMISSION,
                        "Init Connect Permission",
                    )),
                    state_type: PicoConnectState::Idle.as_i32(),
                }),
            ));
        }
    }

    fn send_ch0_keepalive_and_clock_sync(&mut self) {
        let Some(conn_id_str) = self
            .active_transport
            .as_ref()
            .map(|t| t.connection_id.clone().unwrap_or_default())
        else {
            return;
        };
        let ka_seq = self.next_ch0_seq();
        let ka = KeepAliveMessage {
            timestamp_ms: WallUnixMs::now().as_ms(),
            service_id: self.service_id.clone(),
            connection_id: conn_id_str,
            service_version: DEFAULT_SERVICE_VERSION.to_owned(),
        };
        self.send_ch0_packet(&build_keep_alive_request(ka_seq, &ka));

        if self
            .active_transport
            .as_ref()
            .is_some_and(|t| t.ch0_connect_peer_done)
            && self.clock_sync.should_send_outbound(Instant::now())
        {
            let cs_seq = self.next_ch0_seq();
            self.clock_sync.reserve_outbound_seq(cs_seq);
            if let Some(transport) = &self.active_transport {
                let _ = transport.try_send_clock_sync_request(cs_seq);
            }
        }
    }

    fn next_ch0_seq(&mut self) -> u32 {
        self.active_transport
            .as_mut()
            .map_or(1, ActiveTransportHandle::next_ch0_seq)
    }

    fn send_ch0_packet(&self, pkt: &Ch0Packet) {
        if let Some(transport) = &self.active_transport
            && let Ok(raw) = pkt.encode_mux_frame()
        {
            let _ = transport.try_send_control_raw(raw);
        }
    }

    pub(in crate::daemon_core) fn encode_ch1_outbound_frame(
        &self,
        envelope: &Ch1EventEnvelope,
    ) -> Option<Bytes> {
        let ch = self.channel_table.pico_connect_channel()?;
        encode_ch1_mux_frame(ch, envelope).ok()
    }

    pub fn send_ch1_envelope(&self, envelope: &Ch1EventEnvelope) {
        if let Some(transport) = &self.active_transport
            && let Some(raw) = self.encode_ch1_outbound_frame(envelope)
        {
            let _ = transport.try_send_control_raw(raw);
        }
    }

    fn handle_ch1_payload(&mut self, conn_id: ConnId, raw: &[u8]) {
        let Ok(envelope) = decode_ch1_event(raw) else {
            tracing::warn!(
                target: super::LOG_TARGET,
                len = raw.len(),
                "failed to decode Ch1 EventMessage"
            );
            return;
        };
        match envelope {
            Ch1EventEnvelope::PreAuth(pre) => self.handle_pre_auth_ch1(conn_id, pre),
            Ch1EventEnvelope::Auth(auth) => self.handle_auth_ch1(auth),
        }
    }
}
