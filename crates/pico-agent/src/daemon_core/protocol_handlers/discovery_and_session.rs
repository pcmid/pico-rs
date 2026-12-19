use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use pico_ipc::control::DiscoveredHeadsetView;
use pico_ipc::time::WallUnixMs;
use pico_protocol::ch0::SWITCH_NAME_PICO_CONNECT;
use pico_protocol::messages::PicoConnectState;

use crate::connection_slot::{ConnId, ConnectionSlot};
use crate::daemon_core::DaemonCore;
use crate::discovery::DiscoveryEvent;
use crate::protocol_session::ActiveTransportHandle;

impl DaemonCore {
    pub(in crate::daemon_core) fn known_peer_friendly_name(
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

    pub(in crate::daemon_core) fn backfill_discovered_headset_name(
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

    pub(in crate::daemon_core) fn upsert_discovered_headset(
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

    pub(in crate::daemon_core) fn teardown_closed_transport(
        &mut self,
        conn_id: ConnId,
        reason: &str,
    ) {
        let is_slot = self.connection.conn_id() == Some(conn_id);
        let is_active = self
            .active_transport
            .as_ref()
            .is_some_and(|t| t.conn_id == conn_id);
        if !is_slot && !is_active {
            return;
        }
        tracing::info!(
            target: super::LOG_TARGET,
            ?conn_id,
            %reason,
            "tearing down headset TCP session"
        );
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
}
