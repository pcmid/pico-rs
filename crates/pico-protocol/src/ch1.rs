use bytes::Bytes;
use prost::Message;

use crate::error::ProtocolError;
use crate::frame::encode_mux_frame_bytes;
use crate::messages::{
    AddVirtualDisplayRequest, AddVirtualDisplayResponse, ApplyConnectPermissionRequest,
    ApplyConnectPermissionResponse, CancelWifiConnectConfirmRequest, ChangeBodyTrackingStateEvent,
    ChangeConfigEvent, ChangeDisplayStreamingParamRequest, ChangeDisplayStreamingParamResponse,
    ChangeFaceTrackingStateEvent, ChangeHandTrackingStateEvent, ClipboardUpdateEvent,
    CloseDisplayRequest, CloseDisplayResponse, ConnectToExternalDeviceRequest,
    ConnectToExternalDeviceResponse, DesktopStreamingHmdEvent, DeviceBatteryVolumesEvent,
    DisconnectFromPeerDeviceRequest, DisconnectFromPeerDeviceResponse, DynamicCommandEvent,
    EventMessage, GetSteamVrStateRequest, GetSteamVrStateResponse, InputDeviceEvent,
    LaunchSteamVrRequest, LaunchSteamVrResponse, MotionEvent, MouseCursorStyleEvent,
    OperateGameEnvCheckEvent, PchActiveEvent, PchRequestEvent, ResetConnectPermissionEvent,
    SetDisplayResolutionRequest, SetDisplayResolutionResponse, SetStreamingSessionParamRequest,
    SetStreamingSessionParamResponse, StartDisplayDetectRequest, StartDisplayDetectResponse,
    StartDisplayStreamingRequest, StartDisplayStreamingResponse, StartSteamVrStreamingRequest,
    StartSteamVrStreamingResponse, StopDisplayStreamingRequest, StopDisplayStreamingResponse,
    StopSteamVrStreamingRequest, StopSteamVrStreamingResponse, StreamingDebugOptionsEvent,
    UpdateDesktopStreamingStatisticsEvent, UpdateDeviceStateEvent, UpdateDisplayEvent,
    UpdateDisplayLayoutEvent, UpdateGameEnvStateEvent, UpdateSteamVrAppEvent,
    UpdateSteamVrStateEvent, XrShellInputButtonEvent,
};

/// 未进入 `Authorized` 前允许处理的连接握手与权限事件。
#[derive(Clone, Debug, PartialEq)]
pub enum PreAuthCh1Event {
    ResetConnectPermission(ResetConnectPermissionEvent),
    ApplyConnectPermissionRequest(ApplyConnectPermissionRequest),
    ApplyConnectPermissionResponse(Box<ApplyConnectPermissionResponse>),
    ConnectRequest(Box<ConnectToExternalDeviceRequest>),
    ConnectResponse(Box<ConnectToExternalDeviceResponse>),
    CancelWifiConnectConfirm(CancelWifiConnectConfirmRequest),
    UpdateDeviceState(Box<UpdateDeviceStateEvent>),
    UpdateGameEnvState(UpdateGameEnvStateEvent),
    DisconnectRequest(Box<DisconnectFromPeerDeviceRequest>),
    DisconnectResponse(Box<DisconnectFromPeerDeviceResponse>),
}

/// 仅进入 `Authorized` 态后才允许放行处理的业务事件。
#[derive(Clone, Debug, PartialEq)]
pub enum AuthCh1Event {
    ChangeConfig(ChangeConfigEvent),
    ClipboardUpdate(ClipboardUpdateEvent),
    StartDisplayDetectRequest(StartDisplayDetectRequest),
    StartDisplayDetectResponse(StartDisplayDetectResponse),
    AddVirtualDisplayRequest(AddVirtualDisplayRequest),
    AddVirtualDisplayResponse(AddVirtualDisplayResponse),
    UpdateDisplay(UpdateDisplayEvent),
    StartDisplayStreamingRequest(StartDisplayStreamingRequest),
    StartDisplayStreamingResponse(StartDisplayStreamingResponse),
    SetDisplayResolutionRequest(SetDisplayResolutionRequest),
    SetDisplayResolutionResponse(SetDisplayResolutionResponse),
    UpdateDisplayLayout(UpdateDisplayLayoutEvent),
    CloseDisplayRequest(CloseDisplayRequest),
    CloseDisplayResponse(CloseDisplayResponse),
    DesktopStreamingHmd(DesktopStreamingHmdEvent),
    DeviceBatteryVolumes(DeviceBatteryVolumesEvent),
    PchActive(PchActiveEvent),
    PchRequest(PchRequestEvent),
    InputDevice(InputDeviceEvent),
    DynamicCommand(DynamicCommandEvent),
    GetSteamVrStateRequest(GetSteamVrStateRequest),
    GetSteamVrStateResponse(GetSteamVrStateResponse),
    UpdateSteamVrState(UpdateSteamVrStateEvent),
    OperateGameEnvCheck(OperateGameEnvCheckEvent),
    XrShellInputButton(XrShellInputButtonEvent),
    SetStreamingSessionParamRequest(Box<SetStreamingSessionParamRequest>),
    SetStreamingSessionParamResponse(Box<SetStreamingSessionParamResponse>),
    StopDisplayStreamingRequest(StopDisplayStreamingRequest),
    StopDisplayStreamingResponse(StopDisplayStreamingResponse),
    ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest),
    ChangeDisplayStreamingParamResponse(ChangeDisplayStreamingParamResponse),
    UpdateDesktopStreamingStatistics(UpdateDesktopStreamingStatisticsEvent),
    Motion(MotionEvent),
    MouseCursorStyle(MouseCursorStyleEvent),
    LaunchSteamVrRequest(LaunchSteamVrRequest),
    LaunchSteamVrResponse(LaunchSteamVrResponse),
    StartSteamVrStreamingRequest(StartSteamVrStreamingRequest),
    StartSteamVrStreamingResponse(StartSteamVrStreamingResponse),
    StopSteamVrStreamingRequest(StopSteamVrStreamingRequest),
    StopSteamVrStreamingResponse(StopSteamVrStreamingResponse),
    UpdateSteamVrApp(UpdateSteamVrAppEvent),
    ChangeBodyTrackingState(ChangeBodyTrackingStateEvent),
    ChangeHandTrackingState(ChangeHandTrackingStateEvent),
    ChangeFaceTrackingState(ChangeFaceTrackingStateEvent),
    StreamingDebugOptions(StreamingDebugOptionsEvent),
}

impl AuthCh1Event {
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::ChangeConfig(_) => "ChangeConfigEvent",
            Self::ClipboardUpdate(_) => "ClipboardUpdateEvent",
            Self::StartDisplayDetectRequest(_) => "StartDisplayDetectRequest",
            Self::StartDisplayDetectResponse(_) => "StartDisplayDetectResponse",
            Self::AddVirtualDisplayRequest(_) => "AddVirtualDisplayRequest",
            Self::AddVirtualDisplayResponse(_) => "AddVirtualDisplayResponse",
            Self::UpdateDisplay(_) => "UpdateDisplayEvent",
            Self::StartDisplayStreamingRequest(_) => "StartDisplayStreamingRequest",
            Self::StartDisplayStreamingResponse(_) => "StartDisplayStreamingResponse",
            Self::SetDisplayResolutionRequest(_) => "SetDisplayResolutionRequest",
            Self::SetDisplayResolutionResponse(_) => "SetDisplayResolutionResponse",
            Self::UpdateDisplayLayout(_) => "UpdateDisplayLayoutEvent",
            Self::CloseDisplayRequest(_) => "CloseDisplayRequest",
            Self::CloseDisplayResponse(_) => "CloseDisplayResponse",
            Self::DesktopStreamingHmd(_) => "DesktopStreamingHmdEvent",
            Self::DeviceBatteryVolumes(_) => "DeviceBatteryVolumesEvent",
            Self::PchActive(_) => "PCHActiveEvent",
            Self::PchRequest(_) => "PCHRequestEvent",
            Self::InputDevice(_) => "InputDeviceEvent",
            Self::DynamicCommand(_) => "DynamicCommandEvent",
            Self::GetSteamVrStateRequest(_) => "GetSteamVRStateRequest",
            Self::GetSteamVrStateResponse(_) => "GetSteamVRStateResponse",
            Self::UpdateSteamVrState(_) => "UpdateSteamVRStateEvent",
            Self::OperateGameEnvCheck(_) => "OperateGameEnvCheckEvent",
            Self::XrShellInputButton(_) => "XRShellInputButtonEvent",
            Self::SetStreamingSessionParamRequest(_) => "SetStreamingSessionParamRequest",
            Self::SetStreamingSessionParamResponse(_) => "SetStreamingSessionParamResponse",
            Self::StopDisplayStreamingRequest(_) => "StopDisplayStreamingRequest",
            Self::StopDisplayStreamingResponse(_) => "StopDisplayStreamingResponse",
            Self::ChangeDisplayStreamingParamRequest(_) => "ChangeDisplayStreamingParamRequest",
            Self::ChangeDisplayStreamingParamResponse(_) => "ChangeDisplayStreamingParamResponse",
            Self::UpdateDesktopStreamingStatistics(_) => "UpdateDesktopStreamingStatisticsEvent",
            Self::Motion(_) => "MotionEvent",
            Self::MouseCursorStyle(_) => "MouseCursorStyleEvent",
            Self::LaunchSteamVrRequest(_) => "LaunchSteamVRRequest",
            Self::LaunchSteamVrResponse(_) => "LaunchSteamVRResponse",
            Self::StartSteamVrStreamingRequest(_) => "StartSteamVRStreamingRequest",
            Self::StartSteamVrStreamingResponse(_) => "StartSteamVRStreamingResponse",
            Self::StopSteamVrStreamingRequest(_) => "StopSteamVRStreamingRequest",
            Self::StopSteamVrStreamingResponse(_) => "StopSteamVRStreamingResponse",
            Self::UpdateSteamVrApp(_) => "UpdateSteamVRAppEvent",
            Self::ChangeBodyTrackingState(_) => "ChangeBodyTrackingStateEvent",
            Self::ChangeHandTrackingState(_) => "ChangeHandTrackingStateEvent",
            Self::ChangeFaceTrackingState(_) => "ChangeFaceTrackingStateEvent",
            Self::StreamingDebugOptions(_) => "StreamingDebugOptionsEvent",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Ch1EventEnvelope {
    PreAuth(PreAuthCh1Event),
    Auth(AuthCh1Event),
}

impl Ch1EventEnvelope {
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::PreAuth(ev) => match ev {
                PreAuthCh1Event::ResetConnectPermission(_) => "ResetConnectPermissionEvent",
                PreAuthCh1Event::ApplyConnectPermissionRequest(_) => {
                    "ApplyConnectPermissionRequest"
                }
                PreAuthCh1Event::ApplyConnectPermissionResponse(_) => {
                    "ApplyConnectPermissionResponse"
                }
                PreAuthCh1Event::ConnectRequest(_) => "ConnectToExternalDeviceRequest",
                PreAuthCh1Event::ConnectResponse(_) => "ConnectToExternalDeviceResponse",
                PreAuthCh1Event::CancelWifiConnectConfirm(_) => "CancelWifiConnectConfirmRequest",
                PreAuthCh1Event::UpdateDeviceState(_) => "UpdateDeviceStateEvent",
                PreAuthCh1Event::UpdateGameEnvState(_) => "UpdateGameEnvStateEvent",
                PreAuthCh1Event::DisconnectRequest(_) => "DisconnectFromPeerDeviceRequest",
                PreAuthCh1Event::DisconnectResponse(_) => "DisconnectFromPeerDeviceResponse",
            },
            Self::Auth(ev) => ev.event_name(),
        }
    }
}

pub fn encode_ch1_event(envelope: &Ch1EventEnvelope) -> Bytes {
    let contents = match envelope {
        Ch1EventEnvelope::PreAuth(ev) => match ev {
            PreAuthCh1Event::ResetConnectPermission(m) => m.encode_to_vec(),
            PreAuthCh1Event::ApplyConnectPermissionRequest(m) => m.encode_to_vec(),
            PreAuthCh1Event::ApplyConnectPermissionResponse(m) => m.encode_to_vec(),
            PreAuthCh1Event::ConnectRequest(m) => m.encode_to_vec(),
            PreAuthCh1Event::ConnectResponse(m) => m.encode_to_vec(),
            PreAuthCh1Event::CancelWifiConnectConfirm(m) => m.encode_to_vec(),
            PreAuthCh1Event::UpdateDeviceState(m) => m.encode_to_vec(),
            PreAuthCh1Event::UpdateGameEnvState(m) => m.encode_to_vec(),
            PreAuthCh1Event::DisconnectRequest(m) => m.encode_to_vec(),
            PreAuthCh1Event::DisconnectResponse(m) => m.encode_to_vec(),
        },
        Ch1EventEnvelope::Auth(ev) => match ev {
            AuthCh1Event::ChangeConfig(m) => m.encode_to_vec(),
            AuthCh1Event::ClipboardUpdate(m) => m.encode_to_vec(),
            AuthCh1Event::StartDisplayDetectRequest(m) => m.encode_to_vec(),
            AuthCh1Event::StartDisplayDetectResponse(m) => m.encode_to_vec(),
            AuthCh1Event::AddVirtualDisplayRequest(m) => m.encode_to_vec(),
            AuthCh1Event::AddVirtualDisplayResponse(m) => m.encode_to_vec(),
            AuthCh1Event::UpdateDisplay(m) => m.encode_to_vec(),
            AuthCh1Event::StartDisplayStreamingRequest(m) => m.encode_to_vec(),
            AuthCh1Event::StartDisplayStreamingResponse(m) => m.encode_to_vec(),
            AuthCh1Event::SetDisplayResolutionRequest(m) => m.encode_to_vec(),
            AuthCh1Event::SetDisplayResolutionResponse(m) => m.encode_to_vec(),
            AuthCh1Event::UpdateDisplayLayout(m) => m.encode_to_vec(),
            AuthCh1Event::CloseDisplayRequest(m) => m.encode_to_vec(),
            AuthCh1Event::CloseDisplayResponse(m) => m.encode_to_vec(),
            AuthCh1Event::DesktopStreamingHmd(m) => m.encode_to_vec(),
            AuthCh1Event::DeviceBatteryVolumes(m) => m.encode_to_vec(),
            AuthCh1Event::PchActive(m) => m.encode_to_vec(),
            AuthCh1Event::PchRequest(m) => m.encode_to_vec(),
            AuthCh1Event::InputDevice(m) => m.encode_to_vec(),
            AuthCh1Event::DynamicCommand(m) => m.encode_to_vec(),
            AuthCh1Event::GetSteamVrStateRequest(m) => m.encode_to_vec(),
            AuthCh1Event::GetSteamVrStateResponse(m) => m.encode_to_vec(),
            AuthCh1Event::UpdateSteamVrState(m) => m.encode_to_vec(),
            AuthCh1Event::OperateGameEnvCheck(m) => m.encode_to_vec(),
            AuthCh1Event::XrShellInputButton(m) => m.encode_to_vec(),
            AuthCh1Event::SetStreamingSessionParamRequest(m) => m.encode_to_vec(),
            AuthCh1Event::SetStreamingSessionParamResponse(m) => m.encode_to_vec(),
            AuthCh1Event::StopDisplayStreamingRequest(m) => m.encode_to_vec(),
            AuthCh1Event::StopDisplayStreamingResponse(m) => m.encode_to_vec(),
            AuthCh1Event::ChangeDisplayStreamingParamRequest(m) => m.encode_to_vec(),
            AuthCh1Event::ChangeDisplayStreamingParamResponse(m) => m.encode_to_vec(),
            AuthCh1Event::UpdateDesktopStreamingStatistics(m) => m.encode_to_vec(),
            AuthCh1Event::Motion(m) => m.encode_to_vec(),
            AuthCh1Event::MouseCursorStyle(m) => m.encode_to_vec(),
            AuthCh1Event::LaunchSteamVrRequest(m) => m.encode_to_vec(),
            AuthCh1Event::LaunchSteamVrResponse(m) => m.encode_to_vec(),
            AuthCh1Event::StartSteamVrStreamingRequest(m) => m.encode_to_vec(),
            AuthCh1Event::StartSteamVrStreamingResponse(m) => m.encode_to_vec(),
            AuthCh1Event::StopSteamVrStreamingRequest(m) => m.encode_to_vec(),
            AuthCh1Event::StopSteamVrStreamingResponse(m) => m.encode_to_vec(),
            AuthCh1Event::UpdateSteamVrApp(m) => m.encode_to_vec(),
            AuthCh1Event::ChangeBodyTrackingState(m) => m.encode_to_vec(),
            AuthCh1Event::ChangeHandTrackingState(m) => m.encode_to_vec(),
            AuthCh1Event::ChangeFaceTrackingState(m) => m.encode_to_vec(),
            AuthCh1Event::StreamingDebugOptions(m) => m.encode_to_vec(),
        },
    };
    let outer = EventMessage {
        event_type: envelope.event_name().to_owned(),
        contents,
    };
    Bytes::from(outer.encode_to_vec())
}

pub fn encode_ch1_mux_frame(
    channel: u8,
    envelope: &Ch1EventEnvelope,
) -> Result<Bytes, ProtocolError> {
    let payload = encode_ch1_event(envelope);
    encode_mux_frame_bytes(channel, &payload)
}

pub fn decode_ch1_event(raw_event_bytes: &[u8]) -> Result<Ch1EventEnvelope, ProtocolError> {
    let outer = EventMessage::decode(raw_event_bytes)?;
    let body = outer.contents.as_slice();
    let classified = match outer.event_type.as_str() {
        "ResetConnectPermissionEvent" => Ch1EventEnvelope::PreAuth(
            PreAuthCh1Event::ResetConnectPermission(ResetConnectPermissionEvent::decode(body)?),
        ),
        "ApplyConnectPermissionRequest" => {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionRequest(
                ApplyConnectPermissionRequest::decode(body)?,
            ))
        }
        "ApplyConnectPermissionResponse" => {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(Box::new(
                ApplyConnectPermissionResponse::decode(body)?,
            )))
        }
        "ConnectToExternalDeviceRequest" => {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(Box::new(
                ConnectToExternalDeviceRequest::decode(body)?,
            )))
        }
        "ConnectToExternalDeviceResponse" => {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(Box::new(
                ConnectToExternalDeviceResponse::decode(body)?,
            )))
        }
        "CancelWifiConnectConfirmRequest" => {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::CancelWifiConnectConfirm(
                CancelWifiConnectConfirmRequest::decode(body)?,
            ))
        }
        "UpdateDeviceStateEvent" => Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(
            Box::new(UpdateDeviceStateEvent::decode(body)?),
        )),
        "UpdateGameEnvStateEvent" => Ch1EventEnvelope::PreAuth(
            PreAuthCh1Event::UpdateGameEnvState(UpdateGameEnvStateEvent::decode(body)?),
        ),
        "DisconnectFromPeerDeviceRequest" => {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(Box::new(
                DisconnectFromPeerDeviceRequest::decode(body)?,
            )))
        }
        "DisconnectFromPeerDeviceResponse" => {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectResponse(Box::new(
                DisconnectFromPeerDeviceResponse::decode(body)?,
            )))
        }

        "ChangeConfigEvent" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ChangeConfigEvent::decode(body)?))
        }
        "ClipboardUpdateEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::ClipboardUpdate(
            ClipboardUpdateEvent::decode(body)?,
        )),
        "StartDisplayDetectRequest" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayDetectRequest(StartDisplayDetectRequest::decode(body)?),
        ),
        "StartDisplayDetectResponse" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayDetectResponse(StartDisplayDetectResponse::decode(body)?),
        ),
        "AddVirtualDisplayRequest" => Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest::decode(body)?),
        ),
        "AddVirtualDisplayResponse" => Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayResponse(AddVirtualDisplayResponse::decode(body)?),
        ),
        "UpdateDisplayEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(
            UpdateDisplayEvent::decode(body)?,
        )),
        "StartDisplayStreamingRequest" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest::decode(body)?),
        ),
        "StartDisplayStreamingResponse" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(
                StartDisplayStreamingResponse::decode(body)?,
            ))
        }
        "SetDisplayResolutionRequest" => Ch1EventEnvelope::Auth(
            AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest::decode(body)?),
        ),
        "SetDisplayResolutionResponse" => Ch1EventEnvelope::Auth(
            AuthCh1Event::SetDisplayResolutionResponse(SetDisplayResolutionResponse::decode(body)?),
        ),
        "UpdateDisplayLayoutEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(
            UpdateDisplayLayoutEvent::decode(body)?,
        )),
        "CloseDisplayRequest" => Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
            CloseDisplayRequest::decode(body)?,
        )),
        "CloseDisplayResponse" => Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayResponse(
            CloseDisplayResponse::decode(body)?,
        )),
        "DesktopStreamingHmdEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::DesktopStreamingHmd(
            DesktopStreamingHmdEvent::decode(body)?,
        )),
        "DeviceBatteryVolumesEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::DeviceBatteryVolumes(
            DeviceBatteryVolumesEvent::decode(body)?,
        )),
        "PCHActiveEvent" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(PchActiveEvent::decode(body)?))
        }
        "PCHRequestEvent" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::PchRequest(PchRequestEvent::decode(body)?))
        }
        "InputDeviceEvent" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::InputDevice(InputDeviceEvent::decode(body)?))
        }
        "DynamicCommandEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::DynamicCommand(
            DynamicCommandEvent::decode(body)?,
        )),
        "GetSteamVRStateRequest" => Ch1EventEnvelope::Auth(AuthCh1Event::GetSteamVrStateRequest(
            GetSteamVrStateRequest::decode(body)?,
        )),
        "GetSteamVRStateResponse" => Ch1EventEnvelope::Auth(AuthCh1Event::GetSteamVrStateResponse(
            GetSteamVrStateResponse::decode(body)?,
        )),
        "UpdateSteamVRStateEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
            UpdateSteamVrStateEvent::decode(body)?,
        )),
        "OperateGameEnvCheckEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::OperateGameEnvCheck(
            OperateGameEnvCheckEvent::decode(body)?,
        )),
        "XRShellInputButtonEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::XrShellInputButton(
            XrShellInputButtonEvent::decode(body)?,
        )),
        "SetStreamingSessionParamRequest" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(Box::new(
                SetStreamingSessionParamRequest::decode(body)?,
            )))
        }
        "SetStreamingSessionParamResponse" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
                SetStreamingSessionParamResponse::decode(body)?,
            )))
        }
        "StopDisplayStreamingRequest" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StopDisplayStreamingRequest(StopDisplayStreamingRequest::decode(body)?),
        ),
        "StopDisplayStreamingResponse" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StopDisplayStreamingResponse(StopDisplayStreamingResponse::decode(body)?),
        ),
        "ChangeDisplayStreamingParamRequest" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::ChangeDisplayStreamingParamRequest(
                ChangeDisplayStreamingParamRequest::decode(body)?,
            ))
        }
        "ChangeDisplayStreamingParamResponse" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::ChangeDisplayStreamingParamResponse(
                ChangeDisplayStreamingParamResponse::decode(body)?,
            ))
        }
        "UpdateDesktopStreamingStatisticsEvent" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDesktopStreamingStatistics(
                UpdateDesktopStreamingStatisticsEvent::decode(body)?,
            ))
        }
        "MotionEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::Motion(MotionEvent::decode(body)?)),
        "MouseCursorStyleEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::MouseCursorStyle(
            MouseCursorStyleEvent::decode(body)?,
        )),
        "LaunchSteamVRRequest" => Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrRequest(
            LaunchSteamVrRequest::decode(body)?,
        )),
        "LaunchSteamVRResponse" => Ch1EventEnvelope::Auth(AuthCh1Event::LaunchSteamVrResponse(
            LaunchSteamVrResponse::decode(body)?,
        )),
        "StartSteamVRStreamingRequest" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StartSteamVrStreamingRequest(StartSteamVrStreamingRequest::decode(body)?),
        ),
        "StartSteamVRStreamingResponse" => {
            Ch1EventEnvelope::Auth(AuthCh1Event::StartSteamVrStreamingResponse(
                StartSteamVrStreamingResponse::decode(body)?,
            ))
        }
        "StopSteamVRStreamingRequest" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StopSteamVrStreamingRequest(StopSteamVrStreamingRequest::decode(body)?),
        ),
        "StopSteamVRStreamingResponse" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StopSteamVrStreamingResponse(StopSteamVrStreamingResponse::decode(body)?),
        ),
        "UpdateSteamVRAppEvent" => Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrApp(
            UpdateSteamVrAppEvent::decode(body)?,
        )),
        "ChangeBodyTrackingStateEvent" => Ch1EventEnvelope::Auth(
            AuthCh1Event::ChangeBodyTrackingState(ChangeBodyTrackingStateEvent::decode(body)?),
        ),
        "ChangeHandTrackingStateEvent" => Ch1EventEnvelope::Auth(
            AuthCh1Event::ChangeHandTrackingState(ChangeHandTrackingStateEvent::decode(body)?),
        ),
        "ChangeFaceTrackingStateEvent" => Ch1EventEnvelope::Auth(
            AuthCh1Event::ChangeFaceTrackingState(ChangeFaceTrackingStateEvent::decode(body)?),
        ),
        "StreamingDebugOptionsEvent" => Ch1EventEnvelope::Auth(
            AuthCh1Event::StreamingDebugOptions(StreamingDebugOptionsEvent::decode(body)?),
        ),
        other => {
            return Err(ProtocolError::UnknownCh1Event {
                event_name: other.to_owned(),
            });
        }
    };
    Ok(classified)
}
