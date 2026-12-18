use std::net::{IpAddr, SocketAddr};

use pico_ipc::control::{ActiveStreamingMode, ControlCommand, parse_manual_peer_endpoint};
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::config::{OpenXrRuntimeChoice, encode_connect_policy_change_json};
use pico_protocol::messages::ChangeConfigEvent;
use tokio::sync::oneshot;

use super::{DaemonCore, GuiEventAction, PendingManualDial};
use crate::connection_slot::ConnectionSlot;
use crate::gui_ipc::{GuiCommandReply, GuiServerEvent};
use crate::host_input_capture::HostCaptureDeactivateReason;
use crate::protocol_session::ActiveTransportHandle;
use crate::tray::TrayAction;

impl DaemonCore {
    /// 处理 `gui.sock` 事件：
    /// - `ConnectManualPeer` 返回 `ManualDial` 由事件循环异步拨号；
    /// - `ShutdownAgent` 先回包确认并返回 `ShutdownAfterReply` 等待写完刷新后再退出主循环。
    pub fn handle_gui_event(&mut self, event: GuiServerEvent) -> GuiEventAction {
        match event {
            GuiServerEvent::ClientConnected { sink, reply } => {
                let cid = sink.client_id;
                self.gui_clients.insert(cid, sink);
                let live_snapshot = self.build_current_state_view();
                let _ = reply.send(live_snapshot);
                GuiEventAction::None
            }
            GuiServerEvent::ClientDisconnected { client_id } => {
                self.gui_clients.remove(&client_id);
                GuiEventAction::None
            }
            GuiServerEvent::Command {
                client_id,
                command,
                reply,
                ..
            } => match command {
                ControlCommand::ConnectManualPeer { peer_ip, peer_port } => {
                    match self.resolve_manual_peer_target(&peer_ip, peer_port) {
                        Ok(target) => {
                            GuiEventAction::ManualDial(PendingManualDial { target, reply })
                        }
                        Err(err) => {
                            let _ = reply.send(GuiCommandReply::from_result(Err(err)));
                            GuiEventAction::None
                        }
                    }
                }
                ControlCommand::ShutdownAgent => {
                    tracing::info!(
                        client_id,
                        "received ShutdownAgent command from GUI; will exit gracefully after flushing reply"
                    );
                    let (flushed_tx, flushed_rx) = oneshot::channel();
                    let _ = reply.send(GuiCommandReply::ok_with_flush(flushed_tx));
                    GuiEventAction::ShutdownAfterReply(flushed_rx)
                }
                other => {
                    let res = self.execute_control_command(Some(client_id), other);
                    let _ = reply.send(GuiCommandReply::from_result(res));
                    GuiEventAction::None
                }
            },
        }
    }

    /// 异步停服第一阶段：若当前会话支持业务断开（已授权或等待无线确认），先将断开/拒绝报文入队并
    /// 取出底层 TCP 传输句柄交给调用方在短超时内排空写队列，确保头显在连接关闭前真实收到业务报文。
    pub fn prepare_shutdown_disconnect(&mut self) -> Option<ActiveTransportHandle> {
        if self.connection.disconnect_enabled() {
            let _ = self.trigger_user_disconnect();
        } else {
            self.replace_connection(ConnectionSlot::Disconnected);
        }
        self.active_transport.take()
    }

    /// 进程退出前优雅清理活跃头显会话、媒体门禁、共享内存世代、剪贴板/音频与 OpenXR 会话资源（幂等）。
    pub fn cleanup_for_shutdown(&mut self) {
        if self.connection.disconnect_enabled() {
            let _ = self.trigger_user_disconnect();
        }
        self.replace_connection(ConnectionSlot::Disconnected);
        self.desktop_input.shutdown();
        self.last_inbound_activity_at = None;
        if let Some(mut capture) = self.host_input_capture.take() {
            capture.shutdown();
        }
        self.virtual_display_manager.close_all();
        self.active_transport = None;
        self.channel_table.reset();
        self.clipboard_sync.reset_state();
        self.audio_bridge.stop_all();
        self.openxr_registry.clear_all();
        self.vulkan_contexts.clear();
        self.reset_link_and_tracking_telemetry();
        self.gui_clients.clear();
    }

    fn resolve_manual_peer_target(
        &self,
        peer_ip_raw: &str,
        explicit_port: Option<u16>,
    ) -> Result<SocketAddr, String> {
        let (ip, parsed_port) = parse_manual_peer_endpoint(peer_ip_raw)?;
        let port = match (parsed_port, explicit_port) {
            (Some(p), _) => p,
            (None, Some(0)) => {
                return Err("port cannot be 0; valid range is 1..=65535".to_owned());
            }
            (None, Some(p)) => p,
            (None, None) => {
                let ip_str = ip.to_string();
                self.discovered_headsets
                    .values()
                    .find(|d| d.peer_ip == ip_str)
                    .map(|d| d.tcp_port)
                    .ok_or_else(|| {
                        format!(
                            "no port specified and {ip_str} was not found in LAN discovery cache; enter {ip_str}:<port>"
                        )
                    })?
            }
        };
        Ok(SocketAddr::new(IpAddr::V4(ip), port))
    }

    pub fn execute_control_command(
        &mut self,
        client_id: Option<u64>,
        command: ControlCommand,
    ) -> Result<(), String> {
        match command {
            ControlCommand::UpdateStreamingSettings(new_settings) => {
                new_settings
                    .validate()
                    .map_err(|e| format!("streaming settings validation failed: {e}"))?;
                let old = self.config_store.streaming.clone();
                if old == new_settings {
                    return Ok(());
                }
                let patches = old.diff_patches(&new_settings);

                self.config_store.streaming = new_settings;
                self.sync_vr_encode_config_from_streaming();
                self.sync_abr_settings_and_apply();
                self.clipboard_sync
                    .set_enabled(self.config_store.streaming.desktop_clipboard);
                if !self.config_store.streaming.desktop_clipboard
                    && let Some(session) = self.authorized_session_mut()
                {
                    session.pending_remote_clipboard_writes.clear();
                }
                self.audio_bridge.update_policy_with_volume(
                    self.config_store.streaming.audio_output,
                    self.config_store.streaming.audio_mic_enabled,
                    self.config_store.streaming.audio_mic_volume_pct,
                );
                if let Err(err) = self.config_store.save_atomic() {
                    tracing::warn!(?err, "failed to atomically save config file");
                }

                if let Some(is_dp_vr) = self.authorized_session().map(|s| s.is_dp_vr) {
                    for patch in &patches {
                        if let Ok(wire_json) = patch.encode_incremental_wire_json_for_mode(is_dp_vr)
                        {
                            self.send_ch1_envelope(&Ch1EventEnvelope::Auth(
                                AuthCh1Event::ChangeConfig(ChangeConfigEvent {
                                    config_json_string: wire_json,
                                }),
                            ));
                        }
                    }
                }
                self.publish_state_snapshot();
                Ok(())
            }
            ControlCommand::UpdateConnectPolicy {
                confirm_wireless_connect,
                auto_connect,
                auto_km_reverse_control,
            } => {
                let prev_policy = self.config_store.connect_policy.clone();

                self.config_store.connect_policy.confirm_wireless_connect =
                    confirm_wireless_connect;
                self.config_store.connect_policy.auto_connect = auto_connect;
                self.config_store.connect_policy.auto_km_reverse_control = auto_km_reverse_control;
                if let Err(err) = self.config_store.save_atomic() {
                    tracing::warn!(?err, "failed to atomically save connect policy");
                }

                if prev_policy != self.config_store.connect_policy
                    && matches!(self.connection, ConnectionSlot::Authorized { .. })
                    && let Ok(wire_json) =
                        encode_connect_policy_change_json(&self.config_store.connect_policy)
                {
                    self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
                        ChangeConfigEvent {
                            config_json_string: wire_json,
                        },
                    )));
                }

                if prev_policy.auto_km_reverse_control
                    && !auto_km_reverse_control
                    && self.is_pch_control_engaged()
                {
                    self.exit_pch_to_local_desktop(
                        false,
                        HostCaptureDeactivateReason::ModeDisabled,
                        true,
                    );
                } else if !prev_policy.auto_km_reverse_control && auto_km_reverse_control {
                    self.sync_host_input_capture_config();
                    let should_request_handover = self.authorized_session().is_some_and(|s| {
                        s.km_reverse_control_only
                            || s.wireless.active_mode == ActiveStreamingMode::Desktop
                            || s.has_active_video_stream()
                    });
                    if should_request_handover {
                        self.request_pch_handover_from_pc("auto_km_enabled_during_active_session");
                    }
                } else {
                    self.sync_host_input_capture_config();
                }
                self.publish_state_snapshot();
                Ok(())
            }
            ControlCommand::RespondWirelessConfirm {
                request_token,
                accept,
            } => self.respond_wireless_confirm(request_token, accept),
            ControlCommand::DisconnectActiveSession => self.trigger_user_disconnect(),
            ControlCommand::SetLogLevel { min_level } => {
                if let Some(cid) = client_id
                    && !self.set_client_log_level(cid, min_level)
                {
                    return Err(format!("GUI client {cid} not found"));
                }
                Ok(())
            }
            ControlCommand::ConnectManualPeer { .. } => {
                Err("ConnectManualPeer must be executed by the async event loop".to_owned())
            }
            ControlCommand::SetSystemOpenXrRuntime { activate_pico } => {
                match self
                    .openxr_switcher
                    .set_system_openxr_runtime(activate_pico)
                {
                    Ok(()) => {
                        self.openxr_runtime_last_error = None;
                        let synced_runtime = if self.openxr_switcher.is_pico_currently_active() {
                            OpenXrRuntimeChoice::OpenXr
                        } else {
                            OpenXrRuntimeChoice::SteamXr
                        };
                        self.config_store
                            .set_openxr_preferred_runtime(Some(synced_runtime));
                        if let Err(err) = self.config_store.save_atomic() {
                            tracing::warn!(
                                ?err,
                                "failed to atomically save config after switching OpenXR runtime"
                            );
                        }
                        self.publish_state_snapshot();
                        Ok(())
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        self.openxr_runtime_last_error = Some(msg.clone());
                        self.publish_state_snapshot();
                        Err(msg)
                    }
                }
            }
            ControlCommand::SetUiLanguage(pref) => {
                if self.config_store.ui_language != pref {
                    self.config_store.ui_language = pref;
                    if let Err(err) = self.config_store.save_atomic() {
                        tracing::warn!(?err, "failed to atomically save UI language preference");
                    }
                    self.publish_state_snapshot();
                }
                Ok(())
            }
            ControlCommand::ShutdownAgent => Err(
                "ShutdownAgent must be executed by the event loop after flushing reply".to_owned(),
            ),
        }
    }

    pub fn handle_tray_action(&mut self, action: TrayAction) -> bool {
        match action {
            TrayAction::OpenGui => {
                if let Err(err) = self.gui_supervisor.ensure_launched() {
                    tracing::warn!(?err, "failed to open pico-gui from tray");
                }
                false
            }
            TrayAction::Disconnect => {
                let _ = self.trigger_user_disconnect();
                false
            }
            TrayAction::Quit => true,
        }
    }
}
