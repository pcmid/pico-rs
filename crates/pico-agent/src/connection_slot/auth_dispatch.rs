use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope};
use pico_protocol::messages::{InputDeviceEvent, PchActiveEvent, RpcResult};

use super::authorized_session::AuthorizedSession;
use super::link_telemetry::{HmdLinkTelemetry, parse_hmd_link_telemetry};
use super::virtual_display::PhysicalStreamResize;

/// 授权后业务事件分发结果（签名强制要求 `&mut AuthorizedSession`，编译期隔离未授权访问）。
#[derive(Clone, Debug, Default)]
pub struct AuthCh1DispatchResult {
    pub outbound_ch1: Vec<Ch1EventEnvelope>,
    pub qos_rx_kbps: Option<u32>,
    pub hmd_link_telemetry: Option<HmdLinkTelemetry>,
    pub state_changed: bool,
    pub video_streaming_stopped: bool,
    pub closed_display_ids: Vec<String>,
    pub physical_stream_resize: Option<PhysicalStreamResize>,
    pub virtual_stream_resize: Option<(String, u32, u32)>,
}

/// 授权后业务事件分发入口：签名强制要求 `&mut AuthorizedSession`，编译期隔离未授权访问。
pub fn dispatch_authorized_ch1_event(
    session: &mut AuthorizedSession,
    event: &AuthCh1Event,
) -> AuthCh1DispatchResult {
    let mut out = AuthCh1DispatchResult::default();
    match event {
        AuthCh1Event::PchActive(pch) => {
            session.pch_active = pch.active;
            out.state_changed = true;
            // 阶段 1 非对称规则：active=true 原样回显 PCHActiveEvent，active=false 不回显
            if pch.active {
                out.outbound_ch1
                    .push(Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
                        PchActiveEvent {
                            active: true,
                            show_cursor: pch.show_cursor,
                        },
                    )));
            }
        }
        AuthCh1Event::DynamicCommand(cmd) => {
            if cmd.command == "kbd_forward_on" {
                session.kbd_forward_on = true;
            } else if cmd.command == "kbd_forward_off" {
                let was_on = session.kbd_forward_on;
                session.kbd_forward_on = false;
                // 仅在 on -> off 边沿发送 4 字节重置键盘帧
                if was_on {
                    out.outbound_ch1
                        .push(Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(
                            InputDeviceEvent::keyboard_reset(),
                        )));
                }
            } else if cmd.command.starts_with('{')
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&cmd.command)
                && val.get("command").and_then(|v| v.as_str()) == Some("streaming_qos_sample")
                && let Some(rx) = val.get("final_rx_kbps").and_then(|v| v.as_u64())
            {
                out.qos_rx_kbps = Some(rx.min(u64::from(u32::MAX)) as u32);
            }
        }
        AuthCh1Event::AddVirtualDisplayRequest(req) => {
            out.outbound_ch1
                .extend(session.handle_add_virtual_display(req));
            out.state_changed = true;
        }
        AuthCh1Event::SetDisplayResolutionRequest(req) => {
            let (frames, phys_resize) = session.handle_set_display_resolution(req);
            if phys_resize.is_none()
                && let Some(res) = &req.resolution
                && session
                    .virtual_displays
                    .iter()
                    .any(|d| d.display_id == req.display_id)
            {
                let width = res.width.round().max(1.0) as u32;
                let height = res.height.round().max(1.0) as u32;
                out.virtual_stream_resize = Some((req.display_id.clone(), width, height));
            }
            out.outbound_ch1.extend(frames);
            out.physical_stream_resize = phys_resize;
            out.state_changed = true;
        }
        AuthCh1Event::CloseDisplayRequest(req) => {
            let (frames, stopped_streaming) = session.handle_close_display(req);
            out.outbound_ch1.extend(frames);
            out.closed_display_ids = req.display_id.clone();
            out.state_changed = true;
            out.video_streaming_stopped = stopped_streaming;
        }
        AuthCh1Event::StartDisplayDetectRequest(req) => {
            out.outbound_ch1.push(Ch1EventEnvelope::Auth(
                AuthCh1Event::StartDisplayDetectResponse(
                    pico_protocol::messages::StartDisplayDetectResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::success()),
                        display_infos: session.all_wire_display_infos(),
                    },
                ),
            ));
        }
        AuthCh1Event::DeviceBatteryVolumes(bat) => {
            session.apply_battery_event(&bat.device_battery_volume);
            out.state_changed = true;
        }
        AuthCh1Event::DesktopStreamingHmd(ev) => {
            let parsed = parse_hmd_link_telemetry(ev);
            tracing::debug!(
                target: super::LOG_TARGET,
                wifi_band = ?parsed.wifi_band,
                wifi_channel = ?parsed.wifi_channel,
                wifi_link_speed = ?parsed.wifi_link_speed,
                wifi_rssi_dbm = ?parsed.wifi_rssi_dbm,
                wired_bandwidth = ?parsed.wired_bandwidth,
                "parsed DesktopStreamingHmdEvent link telemetry"
            );
            session.hmd_link_telemetry = parsed.clone();
            out.hmd_link_telemetry = Some(parsed);
            out.state_changed = true;
        }
        AuthCh1Event::GetSteamVrStateRequest(req) => {
            out.outbound_ch1.push(Ch1EventEnvelope::Auth(
                AuthCh1Event::GetSteamVrStateResponse(
                    pico_protocol::messages::GetSteamVrStateResponse {
                        request_id: req.request_id.clone(),
                        result: Some(RpcResult::success()),
                        state: 0,
                    },
                ),
            ));
        }
        _ => {}
    }
    out
}
