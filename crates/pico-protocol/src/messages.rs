//! 对照 `docs/STAGE1_PROTOCOL_SPEC.md` 与 `docs/STAGE2_PROTOCOL_SPEC.md` 手写的实证 Protobuf 消息与枚举定义。

mod auth_events;
mod common_and_handshake;
mod stage2_streaming;

pub use crate::input::{
    MOTION_AXIS_HSCROLL, MOTION_AXIS_VSCROLL, MOUSE_BTN_EXTRA, MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE,
    MOUSE_BTN_RIGHT, MOUSE_BTN_SIDE, MouseCursorStyle, PCH_MOUSE_BTN_BACK, PCH_MOUSE_BTN_FORWARD,
    PCH_MOUSE_BTN_LEFT, PCH_MOUSE_BTN_MIDDLE, PCH_MOUSE_BTN_RIGHT,
};

pub use self::auth_events::{
    AddVirtualDisplayRequest, AddVirtualDisplayResponse, ChangeConfigEvent, ClipboardUpdateEvent,
    CloseDisplayRequest, CloseDisplayResponse, DesktopStreamingHmdEvent, DeviceBatteryVolume,
    DeviceBatteryVolumesEvent, DisplayInfo, DisplayResolution, DisplayStreamingParam,
    DynamicCommandEvent, GetSteamVrStateRequest, GetSteamVrStateResponse, InputDeviceEvent,
    PchActiveEvent, PchRequestEvent, Point2D, SetDisplayResolutionRequest,
    SetDisplayResolutionResponse, StartDisplayDetectRequest, StartDisplayDetectResponse,
    StartDisplayStreamingRequest, StartDisplayStreamingResponse, UpdateDisplayEvent,
    UpdateDisplayLayoutEvent, UpdateSteamVrStateEvent, XrShellInputButtonEvent,
};
pub use self::common_and_handshake::{
    AllocateSwitchChannelEvent, ApplyConnectPermissionRequest, ApplyConnectPermissionResponse,
    BatteryDeviceType, BroadcastMessage, CancelWifiConnectConfirmRequest, ClockSyncRequest,
    ClockSyncResponse, ConnectPeerServiceRequest, ConnectPeerServiceResponse,
    ConnectToExternalDeviceRequest, ConnectToExternalDeviceResponse, ConnectionType,
    DEFAULT_APP_VERSION_CODE, DEFAULT_APP_VERSION_NAME, DEFAULT_PCM_BIT_DEPTH,
    DEFAULT_PCM_CHANNELS, DEFAULT_PCM_SAMPLE_RATE, DEFAULT_SERVICE_VERSION, DEFAULT_SESSION_NAME,
    DEFAULT_STREAM_FRAMING_MODE, DEFAULT_UDP_PROBE_MODE, DeviceInfo,
    DisconnectFromPeerDeviceRequest, DisconnectFromPeerDeviceResponse, DisplayType, EventMessage,
    HMD_MOUSE_SCROLL_KEYCODE, HandSide, InputDeviceType, KeepAliveMessage,
    MOTION_ACTION_BUTTON_PRESS, MOTION_ACTION_BUTTON_RELEASE, MOTION_ACTION_CANCEL,
    MOTION_ACTION_DOWN, MOTION_ACTION_HOVER_ENTER, MOTION_ACTION_HOVER_EXIT,
    MOTION_ACTION_HOVER_MOVE, MOTION_ACTION_MOVE, MOTION_ACTION_SCROLL, MOTION_ACTION_UP,
    MOUSE_MOVE_KEYCODE, MOUSE_WHEEL_KEYCODE, OperateGameEnvCheckEvent, PicoConnectAppInfo,
    PicoConnectState, ProcessServiceResponse, RESULT_CODE_FAILED,
    RESULT_CODE_INIT_CONNECT_PERMISSION, RESULT_CODE_INVALID_PEER_CONNECT_STATE,
    RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM, RESULT_CODE_OK, ResetConnectPermissionEvent,
    RpcResult, ServiceInfo, ServiceType, UpdateDeviceStateEvent, UpdateGameEnvStateEvent,
    VR_EYE_TRACK_LEFT, VR_EYE_TRACK_RIGHT, XR_SHELL_SOURCE_CONTROLLER_BUTTON,
    XR_SHELL_SOURCE_DISPLAY_REGION,
};
pub use self::stage2_streaming::{
    AudioCodecKind, AudioCodecParam, AudioTrack, ChangeBodyTrackingStateEvent,
    ChangeDisplayStreamingParamRequest, ChangeDisplayStreamingParamResponse,
    ChangeFaceTrackingStateEvent, ChangeHandTrackingStateEvent, ControlTrack, DisplayStreamStat,
    LaunchSteamVrRequest, LaunchSteamVrResponse, MotionEvent, MouseCursorStyleEvent,
    SessionActionType, SessionParam, SetStreamingSessionParamRequest,
    SetStreamingSessionParamResponse, StartSteamVrStreamingRequest, StartSteamVrStreamingResponse,
    SteamVrState, StopDisplayStreamingRequest, StopDisplayStreamingResponse,
    StopSteamVrStreamingRequest, StopSteamVrStreamingResponse, StreamFramingParam,
    StreamingDebugOptionsEvent, TrackDirection, TransportParam, UdpProbeParam,
    UpdateDesktopStreamingStatisticsEvent, UpdateSteamVrAppEvent, VideoBitDepthKind,
    VideoCodecKind, VideoCodecParam, VideoTrack,
};
