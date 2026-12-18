use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use pico_ipc::control::{ActiveStreamingMode, DiscoveredHeadsetView};
use pico_ipc::time::{MonotonicNs, WallUnixMs};
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, CMD_CONNECT_PEER_SERVICE, CMD_KEEP_ALIVE, CMD_PROCESS_SERVICE_REQUEST,
    Ch0Packet, SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_allocate_switch_channel_response, build_connect_peer_service_response,
    build_keep_alive_request, build_keep_alive_response, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::config::{VerificationMode, encode_full_wire_config_for_mode};
use pico_protocol::device::friendly_headset_name;
use pico_protocol::frame::{MuxFrame, Prc1Preamble};
use pico_protocol::media::is_idr_request_payload;
use pico_protocol::messages::{
    ApplyConnectPermissionResponse, ClockSyncRequest, ClockSyncResponse, ConnectPeerServiceRequest,
    ConnectPeerServiceResponse, ConnectToExternalDeviceResponse, ConnectionType,
    DEFAULT_SERVICE_VERSION, DisconnectFromPeerDeviceResponse, GetSteamVrStateResponse,
    InputDeviceEvent, KeepAliveMessage, MOTION_ACTION_BUTTON_PRESS, MOTION_ACTION_BUTTON_RELEASE,
    MOTION_ACTION_DOWN, MOTION_ACTION_HOVER_ENTER, MOTION_ACTION_HOVER_EXIT,
    MOTION_ACTION_HOVER_MOVE, MOTION_ACTION_MOVE, MOTION_ACTION_SCROLL, MOTION_ACTION_UP,
    PchActiveEvent, PicoConnectState, RESULT_CODE_INIT_CONNECT_PERMISSION,
    RESULT_CODE_INVALID_PEER_CONNECT_STATE, ResetConnectPermissionEvent, RpcResult,
    UpdateDeviceStateEvent, UpdateSteamVrStateEvent, XR_SHELL_SOURCE_DISPLAY_REGION,
};
use prost::Message;

use super::session_state::SessionVirtualDisplayTeardown;
use super::{DaemonCore, WirelessConfirmTimeoutEvent};
use crate::abr::AbrSignalSample;
use crate::channel_table::{ChannelRoute, MediaChannelRole};
use crate::clipboard::RemoteClipboardPlan;
use crate::connection_slot::{
    AuthorizedSession, ConnId, ConnectionSlot, PendingConfirmCtx, VerifiedPermission,
    VirtualDisplayCleanup, build_accept_connect_envelopes, dispatch_authorized_ch1_event,
};
use crate::discovery::DiscoveryEvent;
use crate::host_input_capture::HostCaptureDeactivateReason;
use crate::protocol_session::{
    ActiveTransportHandle, TransportInboundEvent, build_host_app_info_with_gpu,
    build_host_device_info, build_host_service_info,
};

impl DaemonCore {
    pub(super) fn known_peer_friendly_name(
        &self,
        service_id: Option<&str>,
        peer_ip: &str,
    ) -> Option<String> {
        if let Some(transport) = &self.active_transport
            && let Some(name) = &transport.peer_hmd_name
        {
            let matched_id =
                service_id.is_some() && transport.peer_service_id.as_deref() == service_id;
            let matched_ip = !peer_ip.is_empty() && transport.peer_addr.ip().to_string() == peer_ip;
            if matched_id || matched_ip {
                return Some(name.clone());
            }
        }
        match &self.connection {
            ConnectionSlot::Authorized { session, .. } if session.peer_ip == peer_ip => {
                Some(session.hmd_name.clone())
            }
            ConnectionSlot::AwaitingWirelessConfirm { pending, .. }
                if pending.peer_ip == peer_ip =>
            {
                Some(pending.hmd_name.clone())
            }
            _ => None,
        }
    }

    pub(super) fn backfill_discovered_headset_name(
        &mut self,
        peer_service_id: Option<&str>,
        peer_ip: &str,
        display_name: &str,
    ) -> bool {
        let display_name = display_name.trim();
        if display_name.is_empty() {
            return false;
        }
        if let Some(sid) = peer_service_id.filter(|s| !s.is_empty())
            && let Some(entry) = self.discovered_headsets.get_mut(sid)
        {
            if entry.display_name.as_deref() != Some(display_name) {
                entry.display_name = Some(display_name.to_owned());
                return true;
            }
            return false;
        }
        if peer_ip.is_empty() {
            return false;
        }
        let mut changed = false;
        for entry in self.discovered_headsets.values_mut() {
            if entry.peer_ip == peer_ip && entry.display_name.as_deref() != Some(display_name) {
                entry.display_name = Some(display_name.to_owned());
                changed = true;
            }
        }
        changed
    }

    pub(super) fn upsert_discovered_headset(
        &mut self,
        service_id: String,
        peer_ip: IpAddr,
        tcp_port: u16,
        incoming_name: Option<String>,
    ) {
        let peer_ip_str = peer_ip.to_string();
        let now = WallUnixMs::now();
        let mut changed = false;

        if let Some(existing) = self.discovered_headsets.get_mut(&service_id) {
            if existing.peer_ip != peer_ip_str {
                existing.peer_ip = peer_ip_str;
                changed = true;
            }
            if existing.tcp_port != tcp_port {
                existing.tcp_port = tcp_port;
                changed = true;
            }
            if let Some(name) = incoming_name
                && existing.display_name.as_deref() != Some(name.as_str())
            {
                existing.display_name = Some(name);
                changed = true;
            }
            existing.last_seen = now;
        } else {
            let inferred_name = incoming_name
                .or_else(|| self.known_peer_friendly_name(Some(service_id.as_str()), &peer_ip_str));
            self.discovered_headsets.insert(
                service_id.clone(),
                DiscoveredHeadsetView {
                    service_id,
                    display_name: inferred_name,
                    peer_ip: peer_ip_str,
                    tcp_port,
                    last_seen: now,
                },
            );
            changed = true;
        }

        if changed {
            self.publish_state_snapshot();
        }
    }

    /// 构造传递给独立入站预检任务的只读会话快照（预检任务全程不触碰主状态机）。
    pub fn inbound_probe_context(&self) -> crate::protocol_session::InboundProbeContext {
        let stale_cutoff = (self.session_inbound_timeout / 2).max(Duration::from_secs(2));
        let is_stale = self
            .last_inbound_activity_at
            .is_some_and(|last| last.elapsed() >= stale_cutoff);
        let active_sid = self
            .active_transport
            .as_ref()
            .and_then(|t| t.peer_service_id.clone());
        let transport_did = self
            .active_transport
            .as_ref()
            .and_then(|t| t.peer_device_id.clone());

        let guarded_session = if is_stale {
            None
        } else {
            match &self.connection {
                ConnectionSlot::Authorized { session, .. } => {
                    let peer_device_id = session
                        .hmd_device_info
                        .as_ref()
                        .map(|d| d.device_id.trim())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or(transport_did);
                    Some(crate::protocol_session::GuardedSessionInfo {
                        state_type: PicoConnectState::Connected.as_i32(),
                        peer_service_id: active_sid,
                        peer_device_id,
                        last_prc1_token: self.last_prc1_token,
                    })
                }
                ConnectionSlot::AwaitingWirelessConfirm { pending, .. } => {
                    let peer_device_id = pending
                        .hmd_device_info
                        .as_ref()
                        .map(|d| d.device_id.trim())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            pending
                                .pre_verified
                                .as_ref()
                                .map(|v| v.device_id.trim())
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                        .or(transport_did);
                    Some(crate::protocol_session::GuardedSessionInfo {
                        state_type: PicoConnectState::Connecting.as_i32(),
                        peer_service_id: active_sid,
                        peer_device_id,
                        last_prc1_token: self.last_prc1_token,
                    })
                }
                _ => None,
            }
        };

        crate::protocol_session::InboundProbeContext {
            host_service_id: self.service_id.clone(),
            host_gpu_name: self.host_gpu_name.clone(),
            connect_policy: self.config_store.connect_policy.clone(),
            streaming_settings: self.config_store.streaming.clone(),
            guarded_session,
        }
    }

    /// 判断一条已完成独立预检的新入站连接是否允许接管当前主状态机：
    /// - 当前处于空闲/Ch0/Ch1Idle 时放行；
    /// - 当前处于 `Authorized` 或 `AwaitingWirelessConfirm` 且尚未静默超时时，
    ///   仅允许「已在独立预检中通过 Ch1 权限校验且明确匹配同一头显身份（非空 `service_id`/`device_id` 或 `last_prc1_token`）」的连接接管，
    ///   绝不允许未通过 Ch1 鉴权或无身份标识的连接凭同 IP 抢占当前会话或无线确认弹窗。
    pub fn should_accept_inbound_preemption(
        &self,
        probed: &crate::protocol_session::ProbedInboundTcp,
    ) -> bool {
        let Some(guarded) = self.inbound_probe_context().guarded_session else {
            return true;
        };
        if !probed.ch1_permission_verified {
            return false;
        }
        let sid_match = matches!(
            (probed.peer_service_id.as_deref(), guarded.peer_service_id.as_deref()),
            (Some(a), Some(b)) if !a.is_empty() && a == b
        );
        let did_match = matches!(
            (probed.peer_device_id.as_deref(), guarded.peer_device_id.as_deref()),
            (Some(a), Some(b)) if !a.is_empty() && a == b
        );
        let prc1_match = matches!(
            (probed.prc1_token, guarded.last_prc1_token),
            (Some(a), Some(b)) if a == b
        );
        sid_match || did_match || prc1_match
    }

    /// 恢复已在独立预检任务中完成的轻量 Ch0 握手与命名通道状态，直接切至 `Ch1Idle`（不重发 `ResetConnectPermissionEvent`），
    /// 随后由调用方重放预检捕获的 Ch1 `ApplyConnectPermissionRequest`。
    pub fn restore_pre_handshaked_ch0(
        &mut self,
        conn_id: ConnId,
        pre: crate::protocol_session::PreHandshakedInboundState,
    ) {
        if let Some(transport) = self.active_transport.as_mut()
            && transport.conn_id == conn_id
        {
            transport.connection_id = pre.connection_id;
            transport.peer_service_id = pre.peer_service_id;
            transport.peer_device_id = pre.peer_device_id;
            transport.peer_hmd_name = pre.peer_hmd_name;
            transport.ch0_connect_peer_done = true;
            transport.ch0_seq = pre.ch0_seq;
        }
        for (service_name, ch) in pre.named_switch_channels {
            let _ = self
                .channel_table
                .register_named_switch_channel(&service_name, ch);
        }
        if !self.channel_table.is_ch0_handshake_complete() {
            let _ = self
                .channel_table
                .register_named_switch_channel(SWITCH_NAME_PICO_CONNECT, 1);
        }
        if matches!(self.connection, ConnectionSlot::HandshakingCh0 { .. }) {
            let peer_ip = self.connection.peer_ip().unwrap_or_default().to_owned();
            self.replace_connection(ConnectionSlot::Ch1Idle {
                conn_id,
                peer_ip,
                pre_verified: None,
            });
        }
    }

    /// 接管新的头显 TCP 连接（统一通过 `replace_connection` 抢占并经 RAII 清理旧定时器、虚拟屏、SHM 世代、媒体门禁与会话工作线程）。
    pub fn attach_new_transport(&mut self, transport: ActiveTransportHandle) {
        let conn_id = transport.conn_id;
        let peer_ip = transport.peer_addr.ip().to_string();
        if transport.initiated_outbound {
            self.last_prc1_token = Some(transport.prc1_token);
        }
        self.last_inbound_activity_at = Some(transport.last_inbound_at);
        self.active_transport = Some(transport);
        self.channel_table.reset();
        self.clipboard_sync.reset_state();
        self.audio_bridge.stop_all();
        self.clock_sync.clear();
        self.shm_writer
            .update_link_telemetry(0, 0, self.display_period_ns as u64);

        self.replace_connection(ConnectionSlot::HandshakingCh0 { conn_id, peer_ip });
        self.push_streaming_telemetry();
        self.push_link_telemetry(0, 0);
        self.push_tracking_telemetry();
    }

    pub fn handle_discovery_event(&mut self, event: DiscoveryEvent) -> Option<SocketAddr> {
        match event {
            DiscoveryEvent::HeadsetDiscovered {
                service_id,
                peer_ip,
                tcp_port,
                ..
            } => {
                self.upsert_discovered_headset(service_id, peer_ip, tcp_port, None);
                None
            }
            DiscoveryEvent::ManualProbeReceived {
                remote_service_id,
                peer_ip,
                headset_tcp_port,
            } => {
                self.upsert_discovered_headset(remote_service_id, peer_ip, headset_tcp_port, None);
                Some(SocketAddr::new(peer_ip, headset_tcp_port))
            }
        }
    }

    pub(super) fn teardown_closed_transport(&mut self, conn_id: ConnId, reason: &str) {
        let is_slot = self.connection.conn_id() == Some(conn_id);
        let is_active = self
            .active_transport
            .as_ref()
            .is_some_and(|t| t.conn_id == conn_id);
        if !is_slot && !is_active {
            return;
        }
        tracing::info!(?conn_id, %reason, "tearing down headset TCP session");
        if is_active {
            self.active_transport = None;
        }
        if is_slot {
            self.last_inbound_activity_at = None;
            self.channel_table.reset();
            self.clipboard_sync.reset_state();
            self.replace_connection(ConnectionSlot::Disconnected);
            self.reset_link_and_tracking_telemetry();
            self.push_streaming_telemetry();
        }
    }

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
                tracing::debug!(?conn_id, %reason, "underlying TCP connection closed");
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
                        ?conn_id,
                        resuming = is_resuming,
                        "recognized 17-byte PRC1 reconnect preamble"
                    );
                }
                Err(err) => {
                    tracing::warn!(?err, "received invalid PRC1 preamble; ignoring");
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
            tracing::warn!(len = raw.len(), "failed to decode Ch0 control packet");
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
                    tracing::trace!(cmd = other, seq, "ignoring unhandled Ch0 request");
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
                            tracing::warn!(?err, "failed to register local PICOConnect channel");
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
                tracing::trace!(cmd, "received Ch0 notify");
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

    pub(super) fn encode_ch1_outbound_frame(&self, envelope: &Ch1EventEnvelope) -> Option<Bytes> {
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
            tracing::warn!(len = raw.len(), "failed to decode Ch1 EventMessage");
            return;
        };
        match envelope {
            Ch1EventEnvelope::PreAuth(pre) => self.handle_pre_auth_ch1(conn_id, pre),
            Ch1EventEnvelope::Auth(auth) => self.handle_auth_ch1(auth),
        }
    }

    pub(super) fn handle_pre_auth_ch1(&mut self, conn_id: ConnId, event: PreAuthCh1Event) {
        match event {
            PreAuthCh1Event::ApplyConnectPermissionRequest(req) => {
                let hmd_info = req.device_info.clone();
                let raw_name = hmd_info
                    .as_ref()
                    .map(|d| d.device_name.trim())
                    .filter(|n| !n.is_empty());
                let hmd_name = match raw_name {
                    Some(raw) => friendly_headset_name(raw),
                    None => self
                        .active_transport
                        .as_ref()
                        .and_then(|t| t.peer_hmd_name.clone())
                        .unwrap_or_else(|| friendly_headset_name("")),
                };
                if raw_name.is_some() {
                    let peer_service_id = self
                        .active_transport
                        .as_ref()
                        .and_then(|t| t.peer_service_id.clone());
                    let peer_ip = self
                        .connection
                        .peer_ip()
                        .map(str::to_owned)
                        .or_else(|| {
                            self.active_transport
                                .as_ref()
                                .map(|t| t.peer_addr.ip().to_string())
                        })
                        .unwrap_or_default();
                    if let Some(transport) = self.active_transport.as_mut() {
                        transport.peer_hmd_name = Some(hmd_name.clone());
                    }
                    if self.backfill_discovered_headset_name(
                        peer_service_id.as_deref(),
                        &peer_ip,
                        &hmd_name,
                    ) {
                        self.publish_state_snapshot();
                    }
                }
                let device_id = hmd_info
                    .as_ref()
                    .map(|d| d.device_id.clone())
                    .unwrap_or_default();

                let permitted = match self.config_store.connect_policy.verification_mode {
                    VerificationMode::Guest => true,
                    VerificationMode::SameAccount => self
                        .config_store
                        .connect_policy
                        .account_user_id
                        .as_deref()
                        .is_some_and(|uid| !uid.is_empty() && req.token == uid),
                };

                let full_cfg = encode_full_wire_config_for_mode(
                    &self.config_store.streaming,
                    &self.config_store.connect_policy,
                    &[],
                    false,
                )
                .unwrap_or_default();

                let current_state_type = match &self.connection {
                    ConnectionSlot::Authorized { .. } => PicoConnectState::Connected.as_i32(),
                    ConnectionSlot::AwaitingWirelessConfirm { .. } => {
                        PicoConnectState::Connecting.as_i32()
                    }
                    _ => PicoConnectState::Idle.as_i32(),
                };

                if permitted {
                    if let ConnectionSlot::Ch1Idle { pre_verified, .. } = &mut self.connection {
                        *pre_verified = Some(VerifiedPermission {
                            device_id,
                            hmd_name,
                            hmd_device_info: hmd_info,
                        });
                    }
                    let resp =
                        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(
                            Box::new(ApplyConnectPermissionResponse {
                                result: Some(RpcResult::success()),
                                external_device_info: Some(build_host_device_info(
                                    &self.service_id,
                                )),
                                connection_type: ConnectionType::Tcp.as_i32(),
                                state_type: current_state_type,
                                app_info: Some(build_host_app_info_with_gpu(
                                    self.host_gpu_name.as_deref(),
                                )),
                                config_json_string: full_cfg,
                            }),
                        ));
                    self.send_ch1_envelope(&resp);
                } else {
                    let resp =
                        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(
                            Box::new(ApplyConnectPermissionResponse {
                                result: Some(RpcResult::new(-1, "Account verification failed")),
                                external_device_info: Some(build_host_device_info(
                                    &self.service_id,
                                )),
                                connection_type: ConnectionType::Tcp.as_i32(),
                                state_type: current_state_type,
                                app_info: Some(build_host_app_info_with_gpu(
                                    self.host_gpu_name.as_deref(),
                                )),
                                config_json_string: full_cfg,
                            }),
                        ));
                    self.send_ch1_envelope(&resp);
                }
            }
            PreAuthCh1Event::ConnectRequest(req) => {
                if matches!(
                    self.connection,
                    ConnectionSlot::AwaitingWirelessConfirm { .. }
                ) {
                    let dup_resp = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(
                        Box::new(ConnectToExternalDeviceResponse {
                            result: Some(RpcResult::new(
                                RESULT_CODE_INVALID_PEER_CONNECT_STATE,
                                "Invalid Peer PICO Connect State",
                            )),
                            hmd_device_info: req.hmd_device_info,
                            external_device_info: Some(build_host_device_info(&self.service_id)),
                            connection_type: ConnectionType::Tcp.as_i32(),
                            state_type: PicoConnectState::Connecting.as_i32(),
                            config_json_str: String::new(),
                        }),
                    ));
                    self.send_ch1_envelope(&dup_resp);
                    return;
                }

                if let ConnectionSlot::Authorized {
                    conn_id: auth_cid,
                    session,
                } = &self.connection
                    && *auth_cid == conn_id
                {
                    let is_dp_vr = session.is_dp_vr;
                    let km_only = session.km_reverse_control_only;
                    let steamvr_state = session.wireless.steamvr_state;
                    let hmd_info = req
                        .hmd_device_info
                        .clone()
                        .or_else(|| session.hmd_device_info.clone());
                    let full_cfg = encode_full_wire_config_for_mode(
                        &self.config_store.streaming,
                        &self.config_store.connect_policy,
                        &[],
                        is_dp_vr,
                    )
                    .unwrap_or_default();
                    let host_info = Some(build_host_device_info(&self.service_id));
                    let vr_ready = self.is_vr_game_env_ready();
                    tracing::info!(
                        conn_id = conn_id.0,
                        "received duplicate ConnectRequest on already-authorized session; replying idempotently"
                    );
                    for env in
                        build_accept_connect_envelopes(&full_cfg, hmd_info, host_info, vr_ready)
                    {
                        self.send_ch1_envelope(&env);
                    }
                    if !km_only
                        && vr_ready
                        && steamvr_state != pico_protocol::messages::SteamVrState::Standby
                    {
                        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                            AuthCh1Event::UpdateSteamVrState(UpdateSteamVrStateEvent {
                                steamvr_state: steamvr_state.as_i32(),
                            }),
                        ));
                    }
                    return;
                }

                let ConnectionSlot::Ch1Idle {
                    peer_ip,
                    pre_verified,
                    ..
                } = &self.connection
                else {
                    let invalid_resp = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(
                        Box::new(ConnectToExternalDeviceResponse {
                            result: Some(RpcResult::new(
                                RESULT_CODE_INVALID_PEER_CONNECT_STATE,
                                "Invalid Peer PICO Connect State",
                            )),
                            hmd_device_info: req.hmd_device_info,
                            external_device_info: Some(build_host_device_info(&self.service_id)),
                            connection_type: ConnectionType::Tcp.as_i32(),
                            state_type: PicoConnectState::Idle.as_i32(),
                            config_json_str: String::new(),
                        }),
                    ));
                    self.send_ch1_envelope(&invalid_resp);
                    return;
                };

                let peer_ip = peer_ip.clone();
                let pre_verified = pre_verified.clone();

                if self.config_store.connect_policy.verification_mode
                    == VerificationMode::SameAccount
                    && pre_verified.is_none()
                {
                    let full_cfg = encode_full_wire_config_for_mode(
                        &self.config_store.streaming,
                        &self.config_store.connect_policy,
                        &[],
                        false,
                    )
                    .unwrap_or_default();
                    let reject = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(
                        Box::new(ConnectToExternalDeviceResponse {
                            result: Some(RpcResult::failed()),
                            hmd_device_info: req.hmd_device_info,
                            external_device_info: Some(build_host_device_info(&self.service_id)),
                            connection_type: ConnectionType::Tcp.as_i32(),
                            state_type: PicoConnectState::Idle.as_i32(),
                            config_json_str: full_cfg,
                        }),
                    ));
                    self.send_ch1_envelope(&reject);
                    return;
                }

                let hmd_info = req.hmd_device_info.clone().or_else(|| {
                    pre_verified
                        .as_ref()
                        .and_then(|v| v.hmd_device_info.clone())
                });
                let req_raw_name = req
                    .hmd_device_info
                    .as_ref()
                    .map(|d| d.device_name.trim())
                    .filter(|n| !n.is_empty());
                let peer_known_name = self
                    .active_transport
                    .as_ref()
                    .and_then(|t| t.peer_hmd_name.clone());
                let pre_verified_explicit = pre_verified
                    .as_ref()
                    .and_then(|v| v.hmd_device_info.as_ref())
                    .map(|d| d.device_name.trim())
                    .filter(|n| !n.is_empty());

                let (hmd_name, has_explicit_name) = if let Some(raw) = req_raw_name {
                    (friendly_headset_name(raw), true)
                } else if let Some(raw) = pre_verified_explicit {
                    (friendly_headset_name(raw), true)
                } else if let Some(known) = peer_known_name {
                    (known, true)
                } else if let Some(pre) = pre_verified
                    .as_ref()
                    .map(|v| v.hmd_name.trim())
                    .filter(|n| !n.is_empty() && *n != "PICO Headset")
                {
                    (friendly_headset_name(pre), true)
                } else {
                    (friendly_headset_name(""), false)
                };

                if has_explicit_name {
                    let peer_service_id = self
                        .active_transport
                        .as_ref()
                        .and_then(|t| t.peer_service_id.clone());
                    if let Some(transport) = self.active_transport.as_mut() {
                        transport.peer_hmd_name = Some(hmd_name.clone());
                    }
                    let _ = self.backfill_discovered_headset_name(
                        peer_service_id.as_deref(),
                        &peer_ip,
                        &hmd_name,
                    );
                }

                let needs_wireless_confirm = self.config_store.connect_policy.verification_mode
                    == VerificationMode::Guest
                    && self.config_store.connect_policy.confirm_wireless_connect;

                if needs_wireless_confirm {
                    let request_token = self.next_confirm_token();
                    let timeout = self.wireless_confirm_timeout;
                    let deadline = MonotonicNs::now()
                        .saturating_add_ns(timeout.as_nanos().min(i64::MAX as u128) as i64);
                    let abort_handle = self.confirm_timeout_tx.as_ref().map(|tx| {
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(timeout).await;
                            let _ = tx
                                .send(WirelessConfirmTimeoutEvent {
                                    conn_id,
                                    request_token,
                                })
                                .await;
                        })
                        .abort_handle()
                    });

                    let pending = PendingConfirmCtx::new(
                        request_token,
                        hmd_name,
                        peer_ip,
                        deadline,
                        pre_verified,
                        abort_handle,
                    )
                    .with_hmd_device_info(hmd_info)
                    .with_km_reverse_control_only(req.is_only_km_reverse_control);

                    self.replace_connection(ConnectionSlot::AwaitingWirelessConfirm {
                        conn_id,
                        pending,
                    });

                    if self.gui_clients.is_empty()
                        && let Err(err) = self.gui_supervisor.ensure_launched()
                    {
                        tracing::warn!(?err, "failed to launch pico-gui on demand");
                    }
                } else {
                    self.enter_authorized_session(
                        conn_id,
                        hmd_name,
                        peer_ip,
                        hmd_info,
                        req.is_only_km_reverse_control,
                    );
                }
            }
            PreAuthCh1Event::CancelWifiConnectConfirm(_) => {
                let target = match &self.connection {
                    ConnectionSlot::AwaitingWirelessConfirm { conn_id, pending } => Some((
                        pending.hmd_device_info.clone(),
                        ConnectionSlot::Ch1Idle {
                            conn_id: *conn_id,
                            peer_ip: pending.peer_ip.clone(),
                            pre_verified: pending.pre_verified.clone(),
                        },
                    )),
                    _ => None,
                };
                if let Some((hmd_info, next_slot)) = target {
                    self.replace_connection(next_slot);
                    let full_cfg = encode_full_wire_config_for_mode(
                        &self.config_store.streaming,
                        &self.config_store.connect_policy,
                        &[],
                        false,
                    )
                    .unwrap_or_default();
                    self.send_ch1_envelope(&Ch1EventEnvelope::PreAuth(
                        PreAuthCh1Event::UpdateDeviceState(Box::new(UpdateDeviceStateEvent {
                            hmd_device_info: hmd_info,
                            external_device_info: Some(build_host_device_info(&self.service_id)),
                            connection_type: ConnectionType::Tcp.as_i32(),
                            state_type: PicoConnectState::Idle.as_i32(),
                            config_json_string: full_cfg,
                        })),
                    ));
                }
            }
            PreAuthCh1Event::DisconnectRequest(req) => {
                let (hmd_info, next_slot) = match &self.connection {
                    ConnectionSlot::Authorized {
                        conn_id, session, ..
                    } => (
                        session.hmd_device_info.clone().or(req.hmd_device_info),
                        Some(ConnectionSlot::Ch1Idle {
                            conn_id: *conn_id,
                            peer_ip: session.peer_ip.clone(),
                            pre_verified: None,
                        }),
                    ),
                    _ => (req.hmd_device_info, None),
                };
                if let Some(next_slot) = next_slot {
                    self.replace_connection(next_slot);
                } else {
                    self.channel_table.unbind_all_media_channels();
                    self.clipboard_sync.reset_state();
                    self.audio_bridge.stop_all();
                    self.reset_link_and_tracking_telemetry();
                    self.push_streaming_telemetry();
                    self.publish_state_snapshot();
                }

                let resp = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectResponse(
                    Box::new(DisconnectFromPeerDeviceResponse {
                        result: Some(RpcResult::success()),
                        hmd_device_info: hmd_info,
                        external_device_info: Some(build_host_device_info(&self.service_id)),
                        connection_type: ConnectionType::Tcp.as_i32(),
                    }),
                ));
                self.send_ch1_envelope(&resp);
            }
            _ => {}
        }
    }

    fn enter_authorized_session(
        &mut self,
        conn_id: ConnId,
        hmd_name: String,
        peer_ip: String,
        hmd_info: Option<pico_protocol::messages::DeviceInfo>,
        km_reverse_control_only: bool,
    ) {
        let grant = self.media_gate.grant();

        self.clipboard_sync
            .set_enabled(self.config_store.streaming.desktop_clipboard);
        self.audio_bridge.update_policy_with_volume(
            self.config_store.streaming.audio_output,
            self.config_store.streaming.audio_mic_enabled,
            self.config_store.streaming.audio_mic_volume_pct,
        );

        let teardown: Arc<dyn VirtualDisplayCleanup> = Arc::new(SessionVirtualDisplayTeardown {
            manager: Arc::clone(&self.virtual_display_manager),
            extra_hook: self.vdisp_cleanup.clone(),
        });
        let displays = self
            .physical_displays_override
            .clone()
            .unwrap_or_else(crate::capabilities::probe_physical_displays);
        let session = AuthorizedSession::new_with_physical_displays(
            hmd_name,
            peer_ip,
            grant,
            Arc::clone(&self.shm_writer),
            displays,
        )
        .with_hmd_device_info(hmd_info.clone())
        .with_km_reverse_control_only(km_reverse_control_only)
        .with_virtual_display_cleanup(Some(teardown));

        let is_dp_vr = session.is_dp_vr;
        self.replace_connection(ConnectionSlot::Authorized { conn_id, session });

        let full_cfg = encode_full_wire_config_for_mode(
            &self.config_store.streaming,
            &self.config_store.connect_policy,
            &[],
            is_dp_vr,
        )
        .unwrap_or_default();
        let host_info = Some(build_host_device_info(&self.service_id));
        let vr_ready = self.is_vr_game_env_ready();
        for env in build_accept_connect_envelopes(&full_cfg, hmd_info, host_info, vr_ready) {
            self.send_ch1_envelope(&env);
        }
        self.maybe_request_pch_for_km_only_session();
    }

    pub fn handle_wireless_confirm_timeout(&mut self, ev: WirelessConfirmTimeoutEvent) {
        let matches_pending = matches!(
            &self.connection,
            ConnectionSlot::AwaitingWirelessConfirm { conn_id, pending }
                if *conn_id == ev.conn_id && pending.request_token == ev.request_token
        );
        if matches_pending {
            let _ = self.respond_wireless_confirm(ev.request_token, false);
        }
    }

    pub fn respond_wireless_confirm(
        &mut self,
        request_token: u64,
        accept: bool,
    ) -> Result<(), String> {
        let pending_info = match &self.connection {
            ConnectionSlot::AwaitingWirelessConfirm { conn_id, pending }
                if pending.request_token == request_token =>
            {
                Some((
                    *conn_id,
                    pending.hmd_name.clone(),
                    pending.peer_ip.clone(),
                    pending.hmd_device_info.clone(),
                    pending.km_reverse_control_only,
                ))
            }
            _ => None,
        };
        let Some((conn_id, hmd_name, peer_ip, hmd_info, km_only)) = pending_info else {
            return Err(format!(
                "invalid or expired wireless confirmation token: {request_token}"
            ));
        };

        if accept {
            self.enter_authorized_session(conn_id, hmd_name, peer_ip, hmd_info, km_only);
            Ok(())
        } else {
            let full_cfg = encode_full_wire_config_for_mode(
                &self.config_store.streaming,
                &self.config_store.connect_policy,
                &[],
                false,
            )
            .unwrap_or_default();
            let host_info = Some(build_host_device_info(&self.service_id));
            if let Some((frames, next_slot)) = self
                .connection
                .prepare_user_disconnect_envelopes(&full_cfg, host_info)
            {
                for env in &frames {
                    self.send_ch1_envelope(env);
                }
                self.replace_connection(next_slot);
            }
            Ok(())
        }
    }

    pub fn trigger_user_disconnect(&mut self) -> Result<(), String> {
        if !self.connection.disconnect_enabled() {
            return Err(
                "active disconnect is not allowed in the current connection state".to_owned(),
            );
        }
        let (vdisps, is_dp_vr) = match &self.connection {
            ConnectionSlot::Authorized { session, .. } => {
                (session.virtual_displays.clone(), session.is_dp_vr)
            }
            _ => (Vec::new(), false),
        };
        let full_cfg = encode_full_wire_config_for_mode(
            &self.config_store.streaming,
            &self.config_store.connect_policy,
            &vdisps,
            is_dp_vr,
        )
        .unwrap_or_default();
        let host_info = Some(build_host_device_info(&self.service_id));

        if let Some((envelopes, next_slot)) = self
            .connection
            .prepare_user_disconnect_envelopes(&full_cfg, host_info)
        {
            for env in &envelopes {
                self.send_ch1_envelope(env);
            }
            self.replace_connection(next_slot);
        }
        Ok(())
    }

    pub(super) fn handle_auth_ch1(&mut self, event: AuthCh1Event) {
        if !matches!(self.connection, ConnectionSlot::Authorized { .. }) {
            self.security_stats.blocked_unauth_ch1_events = self
                .security_stats
                .blocked_unauth_ch1_events
                .saturating_add(1);
            let event_name = event.event_name();
            tracing::warn!(
                event = event_name,
                "blocked unauthorized AuthCh1Event while not in authorized session"
            );
            tracing::trace!(
                event = event_name,
                payload = ?event,
                "unauthorized AuthCh1Event full payload"
            );
            return;
        }

        match &event {
            AuthCh1Event::ChangeConfig(cfg_ev) => {
                let is_dp_vr = self.authorized_session().is_some_and(|s| s.is_dp_vr);
                self.handle_peer_change_config(&cfg_ev.config_json_string, is_dp_vr);
            }
            AuthCh1Event::ClipboardUpdate(clip_ev) => {
                let Some(session_gen) = self.active_authorized_session_gen() else {
                    return;
                };
                if self.async_clipboard_io {
                    match self
                        .clipboard_sync
                        .prepare_remote_event(session_gen, clip_ev)
                    {
                        Ok(RemoteClipboardPlan::ApplyToHost(normalized)) => {
                            if let Some(session) = self.authorized_session_mut() {
                                session
                                    .pending_remote_clipboard_writes
                                    .push_back(normalized);
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::debug!(?err, "failed to prepare remote clipboard sync event");
                        }
                    }
                } else if let Err(err) = self.clipboard_sync.on_remote_event(session_gen, clip_ev) {
                    tracing::debug!(?err, "failed to process remote clipboard sync event");
                }
            }
            AuthCh1Event::AddVirtualDisplayRequest(req) => {
                self.handle_add_virtual_display_request(req.clone());
            }
            AuthCh1Event::SetDisplayResolutionRequest(req) => {
                self.handle_set_display_resolution_request(req.clone());
            }
            AuthCh1Event::CloseDisplayRequest(req) => {
                self.handle_close_display_request(req.clone());
            }
            AuthCh1Event::StartDisplayStreamingRequest(req) => {
                self.handle_start_display_streaming_request(req.clone());
            }
            AuthCh1Event::ChangeDisplayStreamingParamRequest(req) => {
                self.handle_change_display_streaming_param_request(req.clone());
            }
            AuthCh1Event::StopDisplayStreamingRequest(req) => {
                self.handle_stop_display_streaming_request(
                    req.request_id.clone(),
                    req.display_id.clone(),
                );
            }
            AuthCh1Event::SetStreamingSessionParamResponse(resp) => {
                self.handle_set_streaming_session_param_response((**resp).clone());
            }
            AuthCh1Event::UpdateDesktopStreamingStatistics(stats) => {
                let (changed, updated_rx) = {
                    let Some(session) = self.authorized_session_mut() else {
                        return;
                    };
                    let prev_fps = session.wireless.last_hmd_desktop_fps;
                    let prev_rx_kbps = session.wireless.last_qos_rx_kbps;
                    session.wireless.last_hmd_desktop_fps = stats.fps;
                    if stats.total_rx_bitrate_kbps > 0 {
                        session.wireless.last_qos_rx_kbps = stats.total_rx_bitrate_kbps;
                    }
                    session.wireless.streaming_telemetry.hmd_reported_fps = stats.fps;
                    let changed =
                        prev_fps != stats.fps || prev_rx_kbps != session.wireless.last_qos_rx_kbps;
                    (changed, stats.total_rx_bitrate_kbps > 0)
                };
                if updated_rx {
                    self.sync_abr_telemetry_fields();
                }
                for item in &stats.display_stats {
                    tracing::trace!(
                        display_id = item.trimmed_display_id(),
                        w = item.width,
                        h = item.height,
                        fps = stats.fps,
                        rx_kbps = stats.total_rx_bitrate_kbps,
                        "received headset desktop statistics report"
                    );
                }
                if changed {
                    self.push_streaming_telemetry();
                    self.publish_state_snapshot();
                }
            }
            AuthCh1Event::Motion(ev) => {
                tracing::trace!(
                    display_id = %ev.display_id,
                    action = ev.action,
                    x = ev.norm_x,
                    y = ev.norm_y,
                    axis_type = ev.axis_type,
                    axis_value = ev.axis_value,
                    "received desktop ray / 90Hz reflected motion event"
                );
                let in_pch = self.authorized_session().is_some_and(|s| s.pch_active);
                match ev.action {
                    MOTION_ACTION_HOVER_EXIT => {
                        if let Some(session) = self.authorized_session_mut() {
                            session.pch.in_desktop_window = false;
                        }
                        self.desktop_input.handle_motion_event(ev);
                    }
                    MOTION_ACTION_SCROLL
                    | MOTION_ACTION_HOVER_ENTER
                    | MOTION_ACTION_HOVER_MOVE
                    | MOTION_ACTION_MOVE
                    | MOTION_ACTION_DOWN
                    | MOTION_ACTION_UP
                    | MOTION_ACTION_BUTTON_PRESS
                    | MOTION_ACTION_BUTTON_RELEASE => {
                        if in_pch && let Some(session) = self.authorized_session_mut() {
                            session.pch.in_desktop_window = true;
                        }
                        self.desktop_input.handle_motion_event(ev);
                    }
                    _ => {
                        self.desktop_input.handle_motion_event(ev);
                    }
                }
            }
            AuthCh1Event::XrShellInputButton(ev) => {
                tracing::trace!(
                    sample_time_ms = ev.sample_time_ms,
                    source_type = ev.source_type,
                    button_id = ev.button_id,
                    active = ev.active,
                    "received headset shell input button event"
                );
                if ev.source_type == XR_SHELL_SOURCE_DISPLAY_REGION
                    && let Some(session) = self.authorized_session_mut()
                {
                    session.pch.in_desktop_window = ev.active;
                }
                self.desktop_input.handle_shell_button_event(ev);
            }
            AuthCh1Event::DynamicCommand(cmd) => {
                if cmd.command == "kbd_forward_on" {
                    let in_pch = self
                        .authorized_session_mut()
                        .map(|session| {
                            session.kbd_forward_on = true;
                            session.pch.pending_kbd_forward_off_reset = false;
                            session.pch_active
                        })
                        .unwrap_or(false);
                    if in_pch && let Some(capture) = &self.host_input_capture {
                        capture.set_keyboard_forward(true);
                    }
                } else if cmd.command == "kbd_forward_off" {
                    let has_capture = self.host_input_capture.is_some();
                    let (was_on, in_pch) = self
                        .authorized_session_mut()
                        .map(|session| {
                            let was_on = session.kbd_forward_on;
                            let in_pch = session.pch_active;
                            session.kbd_forward_on = false;
                            if in_pch && has_capture && was_on {
                                session.pch.pending_kbd_forward_off_reset = true;
                            }
                            (was_on, in_pch)
                        })
                        .unwrap_or((false, false));
                    if in_pch && let Some(capture) = &self.host_input_capture {
                        capture.set_keyboard_forward(false);
                    } else if was_on {
                        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                            InputDeviceEvent::keyboard_reset(),
                        )));
                    }
                } else {
                    let (outcome, session_gen, has_active_video_stream) = {
                        let Some(session) = self.authorized_session_mut() else {
                            return;
                        };
                        let outcome = dispatch_authorized_ch1_event(session, &event);
                        if let Some(rx_kbps) = outcome.qos_rx_kbps {
                            session.wireless.last_qos_rx_kbps = rx_kbps;
                        }
                        (
                            outcome,
                            session.media_generation(),
                            session.has_active_video_stream(),
                        )
                    };
                    for env in outcome.outbound_ch1 {
                        self.send_ch1_envelope(&env);
                    }
                    if let Some(rx_kbps) = outcome.qos_rx_kbps {
                        if self.media_gate.is_frame_authorized(session_gen)
                            && has_active_video_stream
                        {
                            let rtt = self.clock_sync.last_measurement().map_or(0, |m| m.rtt_us);
                            self.push_link_telemetry(rtt, rx_kbps);
                        } else {
                            tracing::trace!(
                                rx_kbps,
                                "drop streaming_qos_sample without streaming session"
                            );
                        }
                    }
                }
            }
            AuthCh1Event::PchRequest(req) => {
                tracing::debug!(
                    cursor_screen_object_id = req.cursor_screen_object_id,
                    mouse_position_x = req.mouse_position_x,
                    mouse_position_y = req.mouse_position_y,
                    active = req.active,
                    "received PCHRequestEvent from headset"
                );
                if !req.active && self.is_pch_control_engaged() {
                    let (was_pch_requested, was_capture_active) =
                        self.authorized_session().map_or((false, false), |s| {
                            (s.pch.requested_by_pc, s.pch.host_input_capture_active)
                        });
                    tracing::info!(
                        was_pch_requested,
                        was_capture_active,
                        "headset rejected or cancelled PCH via PCHRequestEvent(active=false); releasing evdev capture and clearing handover buffer"
                    );
                    self.exit_pch_to_local_desktop(
                        true,
                        HostCaptureDeactivateReason::RemoteRequested,
                        true,
                    );
                }
            }
            AuthCh1Event::PchActive(pch) => {
                if pch.active {
                    if self.can_activate_pch() {
                        let (was_pc_handover, buffered_events) =
                            self.authorized_session().map_or((false, 0), |s| {
                                (s.pch.requested_by_pc, s.pch.handover_queue.len())
                            });
                        tracing::info!(
                            was_pc_handover,
                            buffered_events,
                            "activating PCH unified 3D cursor mode (State B) and echoing PCHActiveEvent(active=true)"
                        );
                        self.enter_pch_state_b(Some(pch.show_cursor));
                    } else {
                        let active_mode = self.authorized_session().map(|s| s.wireless.active_mode);
                        tracing::warn!(
                            ?active_mode,
                            has_capture = self.host_input_capture.is_some(),
                            tier = ?self.host_input_capture_tier,
                            "cannot activate PCH: Linux evdev /dev/input capture is unavailable (missing /dev/input/event* read permission or input group membership) or VR stereo mode is active; replying PCHActiveEvent(active=false)"
                        );
                        self.clear_pch_runtime_flags();
                        if let Some(session) = self.authorized_session_mut() {
                            session.pch.pending_deactivate_notify = None;
                        }
                        self.apply_desktop_paint_cursors_to_workers();
                        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
                            PchActiveEvent {
                                active: false,
                                show_cursor: false,
                            },
                        )));
                        self.publish_state_snapshot();
                    }
                } else {
                    self.exit_pch_to_local_desktop(
                        true,
                        HostCaptureDeactivateReason::RemoteRequested,
                        true,
                    );
                }
            }
            AuthCh1Event::InputDevice(ev) => {
                tracing::trace!(
                    device_type = ev.device_type,
                    keycode = ev.keycode,
                    down = ev.down,
                    relative = ?ev.relative,
                    absolute = ?ev.absolute,
                    "received headset input device event"
                );
                self.desktop_input.handle_input_device_event(ev);
            }
            AuthCh1Event::GetSteamVrStateRequest(req) => {
                let req_id = req.request_id.clone();
                let state = self.effective_steamvr_state_for_query();
                self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                    AuthCh1Event::GetSteamVrStateResponse(GetSteamVrStateResponse {
                        request_id: req_id,
                        result: Some(RpcResult::success()),
                        state,
                    }),
                ));
                if state > 0 {
                    self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                        AuthCh1Event::UpdateSteamVrState(UpdateSteamVrStateEvent {
                            steamvr_state: state,
                        }),
                    ));
                }
            }
            AuthCh1Event::OperateGameEnvCheck(_) => {
                self.notify_authorized_game_env_and_steamvr_state();
            }
            AuthCh1Event::LaunchSteamVrRequest(req) => {
                self.handle_launch_steamvr_request(req.request_id.clone());
            }
            AuthCh1Event::StartSteamVrStreamingRequest(req) => {
                self.handle_start_steamvr_streaming_request(req.request_id.clone());
            }
            _ => {
                let (outcome, session_gen, has_active_video_stream) = {
                    let Some(session) = self.authorized_session_mut() else {
                        return;
                    };
                    let outcome = dispatch_authorized_ch1_event(session, &event);
                    if let Some(rx_kbps) = outcome.qos_rx_kbps {
                        session.wireless.last_qos_rx_kbps = rx_kbps;
                    }
                    (
                        outcome,
                        session.media_generation(),
                        session.has_active_video_stream(),
                    )
                };
                for env in outcome.outbound_ch1 {
                    self.send_ch1_envelope(&env);
                }
                if outcome.video_streaming_stopped {
                    self.stop_all_wireless_streaming();
                    if let Err(err) = self.rebind_stage2_inbound_channels(0) {
                        tracing::warn!(
                            ?err,
                            "failed to rebind Stage 2 base inbound channels after stopping stream"
                        );
                    }
                    let rtt = self.clock_sync.last_measurement().map_or(0, |m| m.rtt_us);
                    self.push_link_telemetry(rtt, 0);
                } else if !outcome.closed_display_ids.is_empty() {
                    self.handle_closed_displays_stream_cleanup(&outcome.closed_display_ids);
                }
                if let Some(rx_kbps) = outcome.qos_rx_kbps {
                    if self.media_gate.is_frame_authorized(session_gen) && has_active_video_stream {
                        let rtt = self.clock_sync.last_measurement().map_or(0, |m| m.rtt_us);
                        self.push_link_telemetry(rtt, rx_kbps);
                    } else {
                        tracing::trace!(
                            rx_kbps,
                            "drop streaming_qos_sample without streaming session"
                        );
                    }
                }
                if let Some(resize) = outcome.physical_stream_resize {
                    self.apply_live_desktop_resolution_resize(
                        &resize.display_id,
                        resize.width,
                        resize.height,
                    );
                    if let Some(tx) = &self.physical_stream_resize_tx {
                        let _ = tx.try_send(resize);
                    }
                }
                if outcome.hmd_link_telemetry.is_some() {
                    self.apply_hmd_link_telemetry_to_view();
                    self.push_streaming_telemetry();
                }
                if let Some((vdisp_id, width, height)) = outcome.virtual_stream_resize {
                    self.apply_live_desktop_resolution_resize(&vdisp_id, width, height);
                }
                if outcome.state_changed {
                    self.publish_state_snapshot();
                }
            }
        }
    }
}
