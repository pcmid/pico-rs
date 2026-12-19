use std::sync::Arc;

use pico_ipc::time::MonotonicNs;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event};
use pico_protocol::config::{VerificationMode, encode_full_wire_config_for_mode};
use pico_protocol::device::friendly_headset_name;
use pico_protocol::messages::{
    ApplyConnectPermissionResponse, ConnectToExternalDeviceResponse, ConnectionType,
    DisconnectFromPeerDeviceResponse, PicoConnectState, RESULT_CODE_INVALID_PEER_CONNECT_STATE,
    RpcResult, UpdateDeviceStateEvent, UpdateSteamVrStateEvent,
};

use crate::connection_slot::{
    AuthorizedSession, ConnId, ConnectionSlot, PendingConfirmCtx, VerifiedPermission,
    VirtualDisplayCleanup, build_accept_connect_envelopes,
};
use crate::daemon_core::session_state::SessionVirtualDisplayTeardown;
use crate::daemon_core::{DaemonCore, WirelessConfirmTimeoutEvent};
use crate::protocol_session::{build_host_app_info_with_gpu, build_host_device_info};

impl DaemonCore {
    pub(in crate::daemon_core) fn handle_pre_auth_ch1(
        &mut self,
        conn_id: ConnId,
        event: PreAuthCh1Event,
    ) {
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
                        target: super::LOG_TARGET,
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
                        tracing::warn!(
                            target: super::LOG_TARGET,
                            ?err,
                            "failed to launch pico-gui on demand"
                        );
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
}
