use bytes::Bytes;
use pico_ipc::control::{AuthorizedSessionView, ConnectionStateView, PendingConfirmView};
use pico_ipc::time::MonotonicNs;
use pico_protocol::ch1::{Ch1EventEnvelope, PreAuthCh1Event, encode_ch1_event};
use pico_protocol::messages::{
    ConnectToExternalDeviceResponse, ConnectionType, DeviceInfo, PicoConnectState, RpcResult,
    UpdateDeviceStateEvent, UpdateGameEnvStateEvent,
};
use tokio::task::AbortHandle;

use super::authorized_session::AuthorizedSession;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPermission {
    pub device_id: String,
    pub hmd_name: String,
    pub hmd_device_info: Option<DeviceInfo>,
}

#[derive(Debug)]
pub struct PendingConfirmTimer {
    abort_handle: Option<AbortHandle>,
}

impl PendingConfirmTimer {
    pub const fn new(abort_handle: Option<AbortHandle>) -> Self {
        Self { abort_handle }
    }

    pub fn has_timer(&self) -> bool {
        self.abort_handle.is_some()
    }
}

impl Drop for PendingConfirmTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.abort_handle.take() {
            handle.abort();
        }
    }
}

#[derive(Debug)]
pub struct PendingConfirmCtx {
    pub request_token: u64,
    pub hmd_name: String,
    pub peer_ip: String,
    pub deadline: MonotonicNs,
    pub pre_verified: Option<VerifiedPermission>,
    pub hmd_device_info: Option<DeviceInfo>,
    pub km_reverse_control_only: bool,
    _timer: PendingConfirmTimer,
}

impl PendingConfirmCtx {
    pub fn new(
        request_token: u64,
        hmd_name: String,
        peer_ip: String,
        deadline: MonotonicNs,
        pre_verified: Option<VerifiedPermission>,
        abort_handle: Option<AbortHandle>,
    ) -> Self {
        let hmd_device_info = pre_verified
            .as_ref()
            .and_then(|v| v.hmd_device_info.clone());
        Self {
            request_token,
            hmd_name,
            peer_ip,
            deadline,
            pre_verified,
            hmd_device_info,
            km_reverse_control_only: false,
            _timer: PendingConfirmTimer::new(abort_handle),
        }
    }

    pub fn with_hmd_device_info(mut self, info: Option<DeviceInfo>) -> Self {
        if info.is_some() {
            self.hmd_device_info = info;
        }
        self
    }

    pub fn with_km_reverse_control_only(mut self, km_only: bool) -> Self {
        self.km_reverse_control_only = km_only;
        self
    }

    pub fn remaining_ms(&self, now: MonotonicNs) -> u64 {
        let diff_ns = self.deadline.saturating_sub_ns(now);
        if diff_ns <= 0 {
            0
        } else {
            (diff_ns as u64) / 1_000_000
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectWireAction {
    /// 挂起等待无线确认时拒绝：按阶段 1 实测发送失败 `ConnectToExternalDeviceResponse(Idle)` + `UpdateDeviceStateEvent(Idle)`。
    RejectPendingWirelessConfirm,
    /// 已授权会话主动断开：发送 `DisconnectFromPeerDeviceRequest` 并退回 `Ch1Idle`。
    DisconnectAuthorizedSession,
}

impl DisconnectWireAction {
    pub fn build_ch1_payloads(&self, full_wire_config_json: &str) -> Vec<Bytes> {
        self.build_ch1_envelopes(full_wire_config_json, None, None)
            .iter()
            .map(encode_ch1_event)
            .collect()
    }

    pub fn build_ch1_envelopes(
        &self,
        full_wire_config_json: &str,
        hmd_device_info: Option<DeviceInfo>,
        external_device_info: Option<DeviceInfo>,
    ) -> Vec<Ch1EventEnvelope> {
        match self {
            Self::RejectPendingWirelessConfirm => {
                let resp = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(Box::new(
                    ConnectToExternalDeviceResponse {
                        result: Some(RpcResult::failed()),
                        hmd_device_info: hmd_device_info.clone(),
                        external_device_info: external_device_info.clone(),
                        connection_type: ConnectionType::Tcp.as_i32(),
                        state_type: PicoConnectState::Idle.as_i32(),
                        config_json_str: full_wire_config_json.to_owned(),
                    },
                )));
                let state_ev = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(
                    Box::new(UpdateDeviceStateEvent {
                        hmd_device_info,
                        external_device_info,
                        connection_type: ConnectionType::Tcp.as_i32(),
                        state_type: PicoConnectState::Idle.as_i32(),
                        config_json_string: full_wire_config_json.to_owned(),
                    }),
                ));
                vec![resp, state_ev]
            }
            Self::DisconnectAuthorizedSession => {
                let req = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(Box::new(
                    pico_protocol::messages::DisconnectFromPeerDeviceRequest {
                        hmd_device_info: hmd_device_info.clone(),
                        external_device_info: external_device_info.clone(),
                        connection_type: ConnectionType::Tcp.as_i32(),
                        reason: Some(RpcResult::new(1, "PC app stop connecting")),
                    },
                )));
                let state_ev = Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(
                    Box::new(UpdateDeviceStateEvent {
                        hmd_device_info,
                        external_device_info,
                        connection_type: ConnectionType::Tcp.as_i32(),
                        state_type: PicoConnectState::Idle.as_i32(),
                        config_json_string: full_wire_config_json.to_owned(),
                    }),
                ));
                vec![req, state_ev]
            }
        }
    }
}

/// 构造同意无线连接时需按序发出的两帧 Ch1 报文：
/// ① `ConnectToExternalDeviceResponse(Success, Connected, full_wire_config)`
/// ② `UpdateGameEnvStateEvent(Success | Failed)`（按本机 Vulkan Video VR 编码能力如实上报）
pub fn build_accept_connect_envelopes(
    full_wire_config_json: &str,
    hmd_device_info: Option<DeviceInfo>,
    external_device_info: Option<DeviceInfo>,
    vr_game_env_ready: bool,
) -> Vec<Ch1EventEnvelope> {
    let env_result = if vr_game_env_ready {
        RpcResult::success()
    } else {
        RpcResult::failed()
    };
    vec![
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(Box::new(
            ConnectToExternalDeviceResponse {
                result: Some(RpcResult::success()),
                hmd_device_info,
                external_device_info,
                connection_type: ConnectionType::Tcp.as_i32(),
                state_type: PicoConnectState::Connected.as_i32(),
                config_json_str: full_wire_config_json.to_owned(),
            },
        ))),
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(
            UpdateGameEnvStateEvent {
                result: Some(env_result),
            },
        )),
    ]
}

/// 五态 RAII 连接槽位。
#[allow(clippy::large_enum_variant)]
pub enum ConnectionSlot {
    Disconnected,
    HandshakingCh0 {
        conn_id: ConnId,
        peer_ip: String,
    },
    Ch1Idle {
        conn_id: ConnId,
        peer_ip: String,
        pre_verified: Option<VerifiedPermission>,
    },
    AwaitingWirelessConfirm {
        conn_id: ConnId,
        pending: PendingConfirmCtx,
    },
    Authorized {
        conn_id: ConnId,
        session: AuthorizedSession,
    },
}

impl ConnectionSlot {
    pub const fn conn_id(&self) -> Option<ConnId> {
        match self {
            Self::Disconnected => None,
            Self::HandshakingCh0 { conn_id, .. }
            | Self::Ch1Idle { conn_id, .. }
            | Self::AwaitingWirelessConfirm { conn_id, .. }
            | Self::Authorized { conn_id, .. } => Some(*conn_id),
        }
    }

    pub fn peer_ip(&self) -> Option<&str> {
        match self {
            Self::Disconnected => None,
            Self::HandshakingCh0 { peer_ip, .. } | Self::Ch1Idle { peer_ip, .. } => {
                Some(peer_ip.as_str())
            }
            Self::AwaitingWirelessConfirm { pending, .. } => Some(pending.peer_ip.as_str()),
            Self::Authorized { session, .. } => Some(session.peer_ip.as_str()),
        }
    }

    /// `disconnect_enabled` 与断开线缆报文由同一状态方法同源派生。
    pub const fn disconnect_action(&self) -> Option<DisconnectWireAction> {
        match self {
            Self::Disconnected | Self::HandshakingCh0 { .. } | Self::Ch1Idle { .. } => None,
            Self::AwaitingWirelessConfirm { .. } => {
                Some(DisconnectWireAction::RejectPendingWirelessConfirm)
            }
            Self::Authorized { .. } => Some(DisconnectWireAction::DisconnectAuthorizedSession),
        }
    }

    pub const fn disconnect_enabled(&self) -> bool {
        self.disconnect_action().is_some()
    }

    pub fn to_state_view(&self, now: MonotonicNs) -> ConnectionStateView {
        match self {
            Self::Disconnected => ConnectionStateView::Disconnected,
            Self::HandshakingCh0 { .. } => ConnectionStateView::HandshakingCh0,
            Self::Ch1Idle { .. } => ConnectionStateView::Ch1Idle,
            Self::AwaitingWirelessConfirm { pending, .. } => {
                ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
                    request_token: pending.request_token,
                    hmd_name: pending.hmd_name.clone(),
                    peer_ip: pending.peer_ip.clone(),
                    remaining_ms: pending.remaining_ms(now),
                })
            }
            Self::Authorized { session, .. } => {
                ConnectionStateView::Authorized(AuthorizedSessionView {
                    hmd_name: session.hmd_name.clone(),
                    peer_ip: session.peer_ip.clone(),
                    hmd_battery_percent: session.hmd_battery_percent,
                    left_controller_battery_percent: session.left_controller_battery_percent,
                    right_controller_battery_percent: session.right_controller_battery_percent,
                    is_dp_vr: session.is_dp_vr,
                })
            }
        }
    }

    /// 传输层 EOF 清理：校验 `ConnId` 一致才清理，防止旧连接延迟 EOF 误清已抢占的新连接。
    pub fn clear_on_transport_eof(&mut self, closed_conn: ConnId) -> bool {
        if self.conn_id() == Some(closed_conn) {
            *self = Self::Disconnected;
            true
        } else {
            false
        }
    }

    /// 主动断开或拒绝确认：退回 `Ch1Idle`（保持底层 TCP 与 Ch0 保活不断开）并返回需发送的 Ch1 报文。
    pub fn trigger_user_disconnect(&mut self, full_wire_config_json: &str) -> Option<Vec<Bytes>> {
        let envelopes = self.trigger_user_disconnect_envelopes(full_wire_config_json, None)?;
        Some(envelopes.iter().map(encode_ch1_event).collect())
    }

    /// 生成主动断开或拒绝确认的线缆报文与目标 `Ch1Idle` 槽位（供 `DaemonCore::replace_connection` 统一切换与清理）。
    pub fn prepare_user_disconnect_envelopes(
        &self,
        full_wire_config_json: &str,
        external_device_info: Option<DeviceInfo>,
    ) -> Option<(Vec<Ch1EventEnvelope>, Self)> {
        let action = self.disconnect_action()?;
        let (hmd_device_info, next_slot) = match self {
            Self::AwaitingWirelessConfirm {
                conn_id, pending, ..
            } => (
                pending.hmd_device_info.clone(),
                Self::Ch1Idle {
                    conn_id: *conn_id,
                    peer_ip: pending.peer_ip.clone(),
                    pre_verified: pending.pre_verified.clone(),
                },
            ),
            Self::Authorized {
                conn_id, session, ..
            } => (
                session.hmd_device_info.clone(),
                Self::Ch1Idle {
                    conn_id: *conn_id,
                    peer_ip: session.peer_ip.clone(),
                    pre_verified: None,
                },
            ),
            _ => return None,
        };
        let frames = action.build_ch1_envelopes(
            full_wire_config_json,
            hmd_device_info,
            external_device_info,
        );
        Some((frames, next_slot))
    }

    pub fn trigger_user_disconnect_envelopes(
        &mut self,
        full_wire_config_json: &str,
        external_device_info: Option<DeviceInfo>,
    ) -> Option<Vec<Ch1EventEnvelope>> {
        let (frames, next) =
            self.prepare_user_disconnect_envelopes(full_wire_config_json, external_device_info)?;
        *self = next;
        Some(frames)
    }

    /// 应用层收到头显 `DisconnectFromPeerDeviceRequest` 后退回 `Ch1Idle`，保持底层 TCP 与 Ch0 保活不断开。
    pub fn transition_authorized_to_ch1_idle(&mut self) -> Option<Option<DeviceInfo>> {
        if !matches!(self, Self::Authorized { .. }) {
            return None;
        }
        let prev = std::mem::replace(self, Self::Disconnected);
        if let Self::Authorized { conn_id, session } = prev {
            let peer_ip = session.peer_ip.clone();
            let hmd_info = session.hmd_device_info.clone();
            // `session` 在此作用域退出时 Drop：清零 MediaSessionGate、清理虚拟屏与 SHM session_gen
            drop(session);
            *self = Self::Ch1Idle {
                conn_id,
                peer_ip,
                pre_verified: None,
            };
            Some(hmd_info)
        } else {
            None
        }
    }
}
