//! 对照 `docs/STAGE1_PROTOCOL_SPEC.md` 与 `docs/STAGE2_PROTOCOL_SPEC.md` 手写的实证 Protobuf 消息与枚举定义。

pub const DEFAULT_SERVICE_VERSION: &str = "2.5.6.7";
pub const DEFAULT_APP_VERSION_NAME: &str = "20.6.7";
pub const DEFAULT_APP_VERSION_CODE: i32 = 10;

pub const DEFAULT_SESSION_NAME: &str = "streaming";
pub const DEFAULT_STREAM_FRAMING_MODE: i32 = 3;
pub const VR_EYE_TRACK_LEFT: &str = "left_eye";
pub const VR_EYE_TRACK_RIGHT: &str = "right_eye";
pub const DEFAULT_PCM_CHANNELS: u32 = 2;
pub const DEFAULT_PCM_BIT_DEPTH: u32 = 16;
pub const DEFAULT_PCM_SAMPLE_RATE: u32 = 48_000;
pub const DEFAULT_UDP_PROBE_MODE: i32 = 1;

pub const MOTION_ACTION_DOWN: i32 = 0;
pub const MOTION_ACTION_UP: i32 = 1;
pub const MOTION_ACTION_MOVE: i32 = 2;
pub const MOTION_ACTION_CANCEL: i32 = 3;
pub const MOTION_ACTION_HOVER_MOVE: i32 = 7;
pub const MOTION_ACTION_SCROLL: i32 = 8;
pub const MOTION_ACTION_HOVER_ENTER: i32 = 9;
pub const MOTION_ACTION_HOVER_EXIT: i32 = 10;
pub const MOTION_ACTION_BUTTON_PRESS: i32 = 11;
pub const MOTION_ACTION_BUTTON_RELEASE: i32 = 12;

/// `XRShellInputButtonEvent.source_type` values observed in `S09_desktop.pcapng`:
/// - `2`: controller button event source (paired with `button_id`, e.g. `10004`);
/// - `99`: headset ray pointer display-region presence (`active = true` entered, `false` exited).
pub const XR_SHELL_SOURCE_CONTROLLER_BUTTON: i32 = 2;
pub const XR_SHELL_SOURCE_DISPLAY_REGION: i32 = 99;

pub const RESULT_CODE_OK: i32 = 0;
pub const RESULT_CODE_FAILED: i32 = -1;
pub const RESULT_CODE_INIT_CONNECT_PERMISSION: i32 = 0x1000_03FD;
pub const RESULT_CODE_INVALID_PEER_CONNECT_STATE: i32 = 0x1000_0404;
pub const RESULT_CODE_INVALID_STREAMING_CONTENT_PARAM: i32 = 0x1000_0407;

pub const MOUSE_MOVE_KEYCODE: i32 = 100;
pub const MOUSE_WHEEL_KEYCODE: i32 = 101;

pub use crate::input::{
    MOTION_AXIS_HSCROLL, MOTION_AXIS_VSCROLL, MOUSE_BTN_EXTRA, MOUSE_BTN_LEFT, MOUSE_BTN_MIDDLE,
    MOUSE_BTN_RIGHT, MOUSE_BTN_SIDE, MouseCursorStyle, PCH_MOUSE_BTN_BACK, PCH_MOUSE_BTN_FORWARD,
    PCH_MOUSE_BTN_LEFT, PCH_MOUSE_BTN_MIDDLE, PCH_MOUSE_BTN_RIGHT,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum ServiceType {
    Default = 0,
    StreamingServiceMrExternal = 1,
}

impl ServiceType {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Default),
            1 => Some(Self::StreamingServiceMrExternal),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum ConnectionType {
    Unknown = 0,
    Tcp = 2,
}

impl ConnectionType {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            2 => Some(Self::Tcp),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum PicoConnectState {
    Unknown = 0,
    Idle = 1,
    Connecting = 2,
    Connected = 3,
}

impl PicoConnectState {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::Idle),
            2 => Some(Self::Connecting),
            3 => Some(Self::Connected),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum DisplayType {
    Unknown = 0,
    Physical = 1,
    PicoVirtual = 2,
    Window = 3,
}

impl DisplayType {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::Physical),
            2 => Some(Self::PicoVirtual),
            3 => Some(Self::Window),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum BatteryDeviceType {
    Unknown = 0,
    Head = 1,
    HandController = 2,
}

impl BatteryDeviceType {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::Head),
            2 => Some(Self::HandController),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum HandSide {
    Unknown = 0,
    Left = 1,
    Right = 2,
}

impl HandSide {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::Left),
            2 => Some(Self::Right),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum InputDeviceType {
    /// Keyboard state reset / none (`device_type = 0`, 4-byte `22 00 2a 00` reset frame).
    KeyboardReset = 0,
    /// Mouse motion (`keycode = 100`), wheel (`keycode = 101`), or buttons.
    Mouse = 1,
    /// Apple Carbon virtual keycodes (`kVK_*`).
    KeyboardApple = 2,
    /// Microsoft Windows virtual-key codes (`VK_*`).
    KeyboardWindows = 3,
    /// Linux kernel `evdev` / `uinput` keycodes (`KEY_*`).
    KeyboardUInput = 4,
    /// Android `AKEYCODE_*` keycodes.
    KeyboardAndroid = 5,
}

impl InputDeviceType {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::KeyboardReset),
            1 => Some(Self::Mouse),
            2 => Some(Self::KeyboardApple),
            3 => Some(Self::KeyboardWindows),
            4 => Some(Self::KeyboardUInput),
            5 => Some(Self::KeyboardAndroid),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct BroadcastMessage {
    #[prost(string, tag = "1")]
    pub password: String,
    #[prost(string, tag = "2")]
    pub id: String,
    #[prost(uint32, tag = "3")]
    pub port: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct EventMessage {
    #[prost(string, tag = "2")]
    pub event_type: String,
    #[prost(bytes = "vec", tag = "3")]
    pub contents: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct RpcResult {
    #[prost(int32, tag = "1")]
    pub result_code: i32,
    #[prost(string, tag = "2")]
    pub description: String,
}

impl RpcResult {
    pub fn success() -> Self {
        Self {
            result_code: RESULT_CODE_OK,
            description: "Success".to_owned(),
        }
    }

    pub fn failed() -> Self {
        Self {
            result_code: RESULT_CODE_FAILED,
            description: "Failed".to_owned(),
        }
    }

    pub fn new(result_code: i32, description: impl Into<String>) -> Self {
        Self {
            result_code,
            description: description.into(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct DeviceInfo {
    #[prost(string, tag = "1")]
    pub device_id: String,
    #[prost(string, tag = "2")]
    pub device_name: String,
    #[prost(string, tag = "3")]
    pub device_os_type: String,
    #[prost(string, tag = "4")]
    pub device_version: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct ServiceInfo {
    #[prost(string, tag = "1")]
    pub service_id: String,
    #[prost(string, tag = "2")]
    pub service_name: String,
    #[prost(string, tag = "3")]
    pub service_version: String,
    #[prost(int32, tag = "4")]
    pub service_type: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct PicoConnectAppInfo {
    #[prost(int32, tag = "1001")]
    pub app_version_code: i32,
    #[prost(string, tag = "1002")]
    pub app_version_name: String,
    #[prost(string, tag = "2001")]
    pub platform_type: String,
    #[prost(string, tag = "2002")]
    pub platform_version_name: String,
    #[prost(string, tag = "3001")]
    pub cpu_model: String,
    #[prost(string, tag = "3002")]
    pub memory_size: String,
    #[prost(string, tag = "3003")]
    pub graphics_card: String,
}

// =============================================================================
// Ch0 控制通道载荷结构
// =============================================================================

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ConnectPeerServiceRequest {
    #[prost(message, optional, tag = "1")]
    pub device_info: Option<DeviceInfo>,
    #[prost(message, optional, tag = "2")]
    pub service_info: Option<ServiceInfo>,
    #[prost(string, tag = "3")]
    pub connection_id: String,
    #[prost(string, tag = "4")]
    pub session_token: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ConnectPeerServiceResponse {
    #[prost(message, optional, tag = "1")]
    pub result: Option<RpcResult>,
    #[prost(message, optional, tag = "2")]
    pub device_info: Option<DeviceInfo>,
    #[prost(message, optional, tag = "3")]
    pub service_info: Option<ServiceInfo>,
    #[prost(string, tag = "4")]
    pub connection_id: String,
    #[prost(string, tag = "5")]
    pub session_token: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct AllocateSwitchChannelEvent {
    #[prost(string, tag = "1")]
    pub service_name: String,
    #[prost(uint32, tag = "2")]
    pub channel_id: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ProcessServiceResponse {
    #[prost(message, optional, tag = "3")]
    pub result: Option<RpcResult>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct KeepAliveMessage {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
    #[prost(string, tag = "2")]
    pub service_id: String,
    #[prost(string, tag = "3")]
    pub connection_id: String,
    #[prost(string, tag = "4")]
    pub service_version: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ClockSyncRequest {
    #[prost(uint32, tag = "1")]
    pub seq: u32,
    #[prost(uint64, tag = "2")]
    pub client_send_us: u64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ClockSyncResponse {
    #[prost(uint32, tag = "1")]
    pub seq: u32,
    #[prost(uint64, tag = "2")]
    pub client_send_us: u64,
    #[prost(uint64, tag = "3")]
    pub server_recv_us: u64,
    #[prost(uint64, tag = "4")]
    pub server_send_us: u64,
}

// =============================================================================
// Ch1 PreAuth 授权前握手报文
// =============================================================================

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ResetConnectPermissionEvent {
    #[prost(message, optional, tag = "1")]
    pub reason: Option<RpcResult>,
    #[prost(int32, tag = "101")]
    pub state_type: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ApplyConnectPermissionRequest {
    #[prost(message, optional, tag = "101")]
    pub device_info: Option<DeviceInfo>,
    #[prost(int32, tag = "102")]
    pub connection_type: i32,
    #[prost(string, tag = "201")]
    pub token: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ApplyConnectPermissionResponse {
    #[prost(message, optional, tag = "101")]
    pub result: Option<RpcResult>,
    #[prost(message, optional, tag = "102")]
    pub external_device_info: Option<DeviceInfo>,
    #[prost(int32, tag = "103")]
    pub connection_type: i32,
    #[prost(int32, tag = "104")]
    pub state_type: i32,
    #[prost(message, optional, tag = "201")]
    pub app_info: Option<PicoConnectAppInfo>,
    #[prost(string, tag = "202")]
    pub config_json_string: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ConnectToExternalDeviceRequest {
    #[prost(message, optional, tag = "1")]
    pub external_device_info: Option<DeviceInfo>,
    #[prost(int32, tag = "2")]
    pub connection_type: i32,
    #[prost(string, tag = "3")]
    pub local_address: String,
    #[prost(string, tag = "4")]
    pub peer_address: String,
    #[prost(bool, tag = "5")]
    pub is_only_km_reverse_control: bool,
    #[prost(message, optional, tag = "101")]
    pub hmd_device_info: Option<DeviceInfo>,
    #[prost(message, optional, tag = "102")]
    pub app_info: Option<PicoConnectAppInfo>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ConnectToExternalDeviceResponse {
    #[prost(message, optional, tag = "1")]
    pub result: Option<RpcResult>,
    #[prost(message, optional, tag = "101")]
    pub hmd_device_info: Option<DeviceInfo>,
    #[prost(message, optional, tag = "102")]
    pub external_device_info: Option<DeviceInfo>,
    #[prost(int32, tag = "103")]
    pub connection_type: i32,
    #[prost(int32, tag = "201")]
    pub state_type: i32,
    #[prost(string, tag = "202")]
    pub config_json_str: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct CancelWifiConnectConfirmRequest {
    #[prost(message, optional, tag = "1")]
    pub external_device_info: Option<DeviceInfo>,
    #[prost(int32, tag = "2")]
    pub connection_type: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct UpdateDeviceStateEvent {
    #[prost(message, optional, tag = "101")]
    pub hmd_device_info: Option<DeviceInfo>,
    #[prost(message, optional, tag = "102")]
    pub external_device_info: Option<DeviceInfo>,
    #[prost(int32, tag = "103")]
    pub connection_type: i32,
    #[prost(int32, tag = "104")]
    pub state_type: i32,
    #[prost(string, tag = "202")]
    pub config_json_string: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct UpdateGameEnvStateEvent {
    #[prost(message, optional, tag = "101")]
    pub result: Option<RpcResult>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct OperateGameEnvCheckEvent {
    #[prost(int32, tag = "101")]
    pub operation: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct DisconnectFromPeerDeviceRequest {
    #[prost(message, optional, tag = "101")]
    pub hmd_device_info: Option<DeviceInfo>,
    #[prost(message, optional, tag = "102")]
    pub external_device_info: Option<DeviceInfo>,
    #[prost(int32, tag = "103")]
    pub connection_type: i32,
    #[prost(message, optional, tag = "201")]
    pub reason: Option<RpcResult>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct DisconnectFromPeerDeviceResponse {
    #[prost(message, optional, tag = "1")]
    pub result: Option<RpcResult>,
    #[prost(message, optional, tag = "101")]
    pub hmd_device_info: Option<DeviceInfo>,
    #[prost(message, optional, tag = "102")]
    pub external_device_info: Option<DeviceInfo>,
    #[prost(int32, tag = "103")]
    pub connection_type: i32,
}

// =============================================================================
// Ch1 Auth 授权后业务事件报文
// =============================================================================

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ChangeConfigEvent {
    #[prost(string, tag = "101")]
    pub config_json_string: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ClipboardUpdateEvent {
    #[prost(uint32, tag = "1")]
    pub index: u32,
    #[prost(string, tag = "2")]
    pub mime_type: String,
    #[prost(string, tag = "3")]
    pub text: String,
    #[prost(bytes = "vec", tag = "4")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct DisplayResolution {
    #[prost(float, tag = "1")]
    pub width: f32,
    #[prost(float, tag = "2")]
    pub height: f32,
    #[prost(double, tag = "3")]
    pub scale: f64,
}

#[derive(Clone, PartialEq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct DisplayInfo {
    #[prost(string, tag = "101")]
    pub display_id: String,
    #[prost(int32, tag = "102")]
    pub display_type: i32,
    #[prost(string, tag = "103")]
    pub display_name: String,
    #[prost(uint32, tag = "104")]
    pub refresh_rate_khz: u32,
    #[prost(bool, tag = "105")]
    pub main_display: bool,
    #[prost(bool, tag = "106")]
    pub connected: bool,
    #[prost(bool, tag = "107")]
    pub capturable: bool,
    #[prost(float, tag = "201")]
    pub origin_x: f32,
    #[prost(float, tag = "202")]
    pub origin_y: f32,
    #[prost(message, optional, tag = "203")]
    pub current_resolution: Option<DisplayResolution>,
    #[prost(message, repeated, tag = "204")]
    pub resolution_list: Vec<DisplayResolution>,
    #[prost(int32, tag = "205")]
    pub rotation_clockwise_degree: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DisplayStreamingParam {
    #[prost(string, tag = "101")]
    pub display_id: String,
    #[prost(message, optional, tag = "201")]
    pub resolution: Option<DisplayResolution>,
    #[prost(uint32, tag = "202")]
    pub frame_rate: u32,
    #[prost(uint32, tag = "203")]
    pub bitrate_kbps: u32,
    #[prost(message, optional, tag = "301")]
    pub reason: Option<RpcResult>,
    #[prost(message, optional, tag = "302")]
    pub capture_resolution: Option<DisplayResolution>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct StartDisplayDetectRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct StartDisplayDetectResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
    #[prost(message, repeated, tag = "201")]
    pub display_infos: Vec<DisplayInfo>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct AddVirtualDisplayRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(uint32, tag = "201")]
    pub frame_rate: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AddVirtualDisplayResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
    #[prost(message, optional, tag = "201")]
    pub display_info: Option<DisplayInfo>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct UpdateDisplayEvent {
    #[prost(bool, tag = "101")]
    pub add_flag: bool,
    #[prost(message, optional, tag = "201")]
    pub display_info: Option<DisplayInfo>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct StartDisplayStreamingRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, repeated, tag = "102")]
    pub streaming_params: Vec<DisplayStreamingParam>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct StartDisplayStreamingResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
    #[prost(message, repeated, tag = "201")]
    pub streaming_params: Vec<DisplayStreamingParam>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetDisplayResolutionRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(string, tag = "201")]
    pub display_id: String,
    #[prost(message, optional, tag = "202")]
    pub resolution: Option<DisplayResolution>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetDisplayResolutionResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
    #[prost(string, tag = "201")]
    pub display_id: String,
    #[prost(message, optional, tag = "202")]
    pub resolution: Option<DisplayResolution>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct UpdateDisplayLayoutEvent {
    #[prost(message, repeated, tag = "101")]
    pub display_info: Vec<DisplayInfo>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct CloseDisplayRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(string, repeated, tag = "201")]
    pub display_id: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct CloseDisplayResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
    #[prost(string, repeated, tag = "201")]
    pub display_id: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct DesktopStreamingHmdEvent {
    #[prost(string, tag = "1")]
    pub wireless_channel: String,
    #[prost(string, tag = "2")]
    pub wireless_rssi: String,
    #[prost(string, tag = "3")]
    pub wireless_speed: String,
    #[prost(string, tag = "4")]
    pub wireless_frequency: String,
    #[prost(string, tag = "10")]
    pub usb_type: String,
    #[prost(string, tag = "11")]
    pub usb_speed: String,
    #[prost(string, repeated, tag = "12")]
    pub display_names: Vec<String>,
    #[prost(string, repeated, tag = "13")]
    pub display_id: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct DeviceBatteryVolume {
    #[prost(int32, tag = "1")]
    pub device_type: i32,
    #[prost(int32, tag = "2")]
    pub hand_side: i32,
    #[prost(bool, tag = "3")]
    pub active: bool,
    #[prost(uint32, tag = "4")]
    pub battery_percent: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct DeviceBatteryVolumesEvent {
    #[prost(message, repeated, tag = "1")]
    pub device_battery_volume: Vec<DeviceBatteryVolume>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct PchActiveEvent {
    #[prost(bool, tag = "1")]
    pub active: bool,
    #[prost(bool, tag = "2")]
    pub show_cursor: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PchRequestEvent {
    #[prost(uint64, tag = "1")]
    pub cursor_screen_object_id: u64,
    #[prost(float, tag = "2")]
    pub mouse_position_x: f32,
    #[prost(float, tag = "3")]
    pub mouse_position_y: f32,
    #[prost(bool, tag = "4")]
    pub active: bool,
}

impl PchRequestEvent {
    pub fn enter(
        cursor_screen_object_id: u64,
        mouse_position_x: f32,
        mouse_position_y: f32,
    ) -> Self {
        Self {
            cursor_screen_object_id: if cursor_screen_object_id == 0 {
                1
            } else {
                cursor_screen_object_id
            },
            mouse_position_x: if mouse_position_x.is_finite() {
                mouse_position_x.clamp(0.0, 1.0)
            } else {
                0.5
            },
            mouse_position_y: if mouse_position_y.is_finite() {
                mouse_position_y.clamp(0.0, 1.0)
            } else {
                0.5
            },
            active: true,
        }
    }

    pub fn exit(
        cursor_screen_object_id: u64,
        mouse_position_x: f32,
        mouse_position_y: f32,
    ) -> Self {
        Self {
            cursor_screen_object_id: if cursor_screen_object_id == 0 {
                1
            } else {
                cursor_screen_object_id
            },
            mouse_position_x: if mouse_position_x.is_finite() {
                mouse_position_x.clamp(0.0, 1.0)
            } else {
                0.5
            },
            mouse_position_y: if mouse_position_y.is_finite() {
                mouse_position_y.clamp(0.0, 1.0)
            } else {
                0.5
            },
            active: false,
        }
    }

    pub const fn cancel() -> Self {
        Self {
            cursor_screen_object_id: 0,
            mouse_position_x: 0.0,
            mouse_position_y: 0.0,
            active: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct Point2D {
    #[prost(float, tag = "1")]
    pub x: f32,
    #[prost(float, tag = "2")]
    pub y: f32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct InputDeviceEvent {
    #[prost(int32, tag = "1")]
    pub device_type: i32,
    #[prost(int32, tag = "2")]
    pub keycode: i32,
    #[prost(bool, tag = "3")]
    pub down: bool,
    #[prost(message, optional, tag = "4")]
    pub relative: Option<Point2D>,
    #[prost(message, optional, tag = "5")]
    pub absolute: Option<Point2D>,
}

impl InputDeviceEvent {
    pub const fn device_type_enum(&self) -> Option<InputDeviceType> {
        InputDeviceType::from_i32(self.device_type)
    }

    pub fn keyboard_reset() -> Self {
        Self {
            device_type: InputDeviceType::KeyboardReset.as_i32(),
            keycode: 0,
            down: false,
            relative: Some(Point2D { x: 0.0, y: 0.0 }),
            absolute: Some(Point2D { x: 0.0, y: 0.0 }),
        }
    }

    pub fn keyboard_uinput(evdev_code: u16, down: bool) -> Self {
        Self::keyboard_event(InputDeviceType::KeyboardUInput, i32::from(evdev_code), down)
    }

    pub fn keyboard_event(device_type: InputDeviceType, keycode: i32, down: bool) -> Self {
        Self {
            device_type: device_type.as_i32(),
            keycode,
            down,
            relative: None,
            absolute: None,
        }
    }

    pub fn mouse_move_relative(dx: f32, dy: f32) -> Self {
        Self {
            device_type: InputDeviceType::Mouse.as_i32(),
            keycode: MOUSE_MOVE_KEYCODE,
            down: false,
            relative: Some(Point2D { x: dx, y: dy }),
            absolute: None,
        }
    }

    pub fn mouse_button(button_keycode: i32, down: bool) -> Self {
        Self {
            device_type: InputDeviceType::Mouse.as_i32(),
            keycode: button_keycode,
            down,
            relative: None,
            absolute: None,
        }
    }

    pub fn mouse_button_evdev(evdev_button: u32, down: bool) -> Option<Self> {
        crate::input::evdev_mouse_button_to_pico(evdev_button)
            .map(|keycode| Self::mouse_button(keycode, down))
    }

    pub fn mouse_scroll(delta_x: f32, delta_y: f32) -> Self {
        Self {
            device_type: InputDeviceType::Mouse.as_i32(),
            keycode: MOUSE_WHEEL_KEYCODE,
            down: false,
            relative: Some(Point2D {
                x: delta_x,
                y: delta_y,
            }),
            absolute: Some(Point2D { x: 0.0, y: 0.0 }),
        }
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct DynamicCommandEvent {
    #[prost(string, tag = "1")]
    pub command: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct GetSteamVrStateRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct GetSteamVrStateResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
    #[prost(int32, tag = "201")]
    pub state: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct UpdateSteamVrStateEvent {
    #[prost(int32, tag = "101")]
    pub steamvr_state: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct XrShellInputButtonEvent {
    #[prost(uint64, tag = "101")]
    pub sample_time_ms: u64,
    #[prost(int32, tag = "201")]
    pub source_type: i32,
    #[prost(int32, tag = "202")]
    pub button_id: i32,
    #[prost(bool, tag = "203")]
    pub active: bool,
}

// =============================================================================
// 阶段 2 新增枚举与会话协商 / 桌面控制 / SteamVR 生命周期报文
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum SessionActionType {
    /// 停视频过渡态（proto3 默认值 0，线缆省略 `tag 201`）。
    Transition = 0,
    /// 桌面串流态（`tag 201 = 1`）。
    Desktop = 1,
    /// SteamVR / VR 双目串流态（`tag 201 = 2`）。
    SteamVr = 2,
}

impl SessionActionType {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Transition),
            1 => Some(Self::Desktop),
            2 => Some(Self::SteamVr),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum AudioCodecKind {
    Unknown = 0,
    Pcm = 1,
}

impl AudioCodecKind {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::Pcm),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum VideoCodecKind {
    Unknown = 0,
    Avc = 1,
    Hevc = 2,
    Av1 = 3,
}

impl VideoCodecKind {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::Avc),
            2 => Some(Self::Hevc),
            3 => Some(Self::Av1),
            _ => None,
        }
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[repr(i32)]
pub enum VideoBitDepthKind {
    #[default]
    Bit8 = 0,
    Bit10 = 1,
}

impl VideoBitDepthKind {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Bit8),
            1 => Some(Self::Bit10),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum TrackDirection {
    Unknown = 0,
    Send = 1,
    Recv = 2,
    Duplex = 3,
}

impl TrackDirection {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::Send),
            2 => Some(Self::Recv),
            3 => Some(Self::Duplex),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum SteamVrState {
    Stopped = 0,
    Standby = 1,
    Ready = 2,
    Streaming = 3,
}

impl SteamVrState {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Stopped),
            1 => Some(Self::Standby),
            2 => Some(Self::Ready),
            3 => Some(Self::Streaming),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct TransportParam {
    #[prost(int32, tag = "1")]
    pub connection_type: i32,
    #[prost(int32, tag = "4")]
    pub direction: i32,
    #[prost(uint32, tag = "5")]
    pub channel_id: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct StreamFramingParam {
    #[prost(int32, tag = "1")]
    pub mode: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct AudioCodecParam {
    #[prost(int32, tag = "1")]
    pub codec: i32,
    #[prost(uint32, tag = "2")]
    pub channels: u32,
    #[prost(uint32, tag = "3")]
    pub bit_depth: u32,
    #[prost(uint32, tag = "4")]
    pub sample_rate: u32,
}

impl AudioCodecParam {
    pub fn default_pcm_48k_stereo() -> Self {
        Self {
            codec: AudioCodecKind::Pcm.as_i32(),
            channels: DEFAULT_PCM_CHANNELS,
            bit_depth: DEFAULT_PCM_BIT_DEPTH,
            sample_rate: DEFAULT_PCM_SAMPLE_RATE,
        }
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct AudioTrack {
    #[prost(string, tag = "1")]
    pub track_id: String,
    #[prost(message, optional, tag = "2")]
    pub codec_param: Option<AudioCodecParam>,
    #[prost(message, optional, tag = "3")]
    pub transport: Option<TransportParam>,
    #[prost(message, optional, tag = "4")]
    pub framing: Option<StreamFramingParam>,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct VideoCodecParam {
    #[prost(int32, tag = "1")]
    pub codec: i32,
    #[prost(uint32, tag = "2")]
    pub coded_width: u32,
    #[prost(uint32, tag = "3")]
    pub coded_height: u32,
    #[prost(uint32, tag = "4")]
    pub bitrate_kbps: u32,
    #[prost(uint32, tag = "5")]
    pub frame_rate: u32,
    #[serde(default)]
    #[prost(bool, tag = "6")]
    pub slice_enabled: bool,
    #[serde(default)]
    #[prost(uint32, tag = "7")]
    pub gop: u32,
    /// `0` = 8-bit（省略），`1` = 10-bit（头显 MediaCodec 依此选择 `HEVCProfileMain10`）。
    #[serde(default)]
    #[prost(int32, tag = "8")]
    pub bit_depth: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct VideoTrack {
    #[prost(string, tag = "1")]
    pub track_id: String,
    /// 桌面态为显示器 `display_id`，VR 态固定为 `"left_eye"` / `"right_eye"`。
    #[prost(string, tag = "2")]
    pub display_or_eye_name: String,
    #[prost(message, optional, tag = "3")]
    pub codec_param: Option<VideoCodecParam>,
    #[prost(message, optional, tag = "4")]
    pub transport: Option<TransportParam>,
    #[prost(message, optional, tag = "5")]
    pub framing: Option<StreamFramingParam>,
    #[prost(uint32, tag = "6")]
    pub src_width: u32,
    #[prost(uint32, tag = "7")]
    pub src_height: u32,
    /// 桌面态为显示器原始像素宽；VR 态为未做 64 对齐的有效压缩宽 `effective_width`（头显 `InitPreviewModule` 按 `effective / coded` 裁剪填充边）。
    #[prost(uint32, tag = "8")]
    pub display_width: u32,
    /// 桌面态为显示器原始像素高；VR 态为未做 64 对齐的有效压缩高 `effective_height`。
    #[prost(uint32, tag = "9")]
    pub display_height: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct ControlTrack {
    #[prost(string, tag = "1")]
    pub track_id: String,
    #[prost(message, optional, tag = "2")]
    pub transport: Option<TransportParam>,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct UdpProbeParam {
    #[prost(uint32, tag = "1")]
    pub port: u32,
    #[prost(uint64, tag = "2")]
    pub probe_session_id: u64,
    #[prost(int32, tag = "3")]
    pub mode_or_version: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct SessionParam {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(string, tag = "2")]
    pub session_name: String,
    #[prost(message, repeated, tag = "4")]
    pub audio_tracks: Vec<AudioTrack>,
    #[prost(message, repeated, tag = "5")]
    pub video_tracks: Vec<VideoTrack>,
    #[prost(message, optional, tag = "6")]
    pub control_track: Option<ControlTrack>,
    #[prost(message, optional, tag = "7")]
    pub udp_probe: Option<UdpProbeParam>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct SetStreamingSessionParamRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
    /// `0`（省略）= 过渡态，`1` = 桌面态，`2` = VR 双目态。
    #[prost(int32, tag = "201")]
    pub action_type: i32,
    #[prost(message, optional, tag = "202")]
    pub session_param: Option<SessionParam>,
    /// 桌面起流/增屏携桌面 JSON；VR 起流携 VR `game` JSON；过渡态与切分辨率留空省略。
    #[prost(string, tag = "203")]
    pub config_json: String,
    /// 起流/增屏/VR 携带音频 JSON；过渡态与切分辨率留空省略。
    #[prost(string, tag = "204")]
    pub audio_config_json: String,
}

/// 注意实测无 `102: RpcResult` 字段。
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct SetStreamingSessionParamResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(int32, tag = "201")]
    pub action_type: i32,
    #[prost(message, optional, tag = "202")]
    pub session_param: Option<SessionParam>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct StopDisplayStreamingRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(int32, tag = "201")]
    pub reason_or_flag: i32,
    #[prost(string, tag = "202")]
    pub display_id: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct StopDisplayStreamingResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
}

/// 关键 tag 陷阱：与 `StartDisplayStreamingRequest`（tag `102`）不同，本请求的列表在 `tag 201`！
#[derive(Clone, PartialEq, prost::Message)]
pub struct ChangeDisplayStreamingParamRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, repeated, tag = "201")]
    pub streaming_params: Vec<DisplayStreamingParam>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ChangeDisplayStreamingParamResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
    #[prost(message, repeated, tag = "201")]
    pub streaming_params: Vec<DisplayStreamingParam>,
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct DisplayStreamStat {
    /// 线缆实测末尾携带 `\0` C 字符串结束符；请优先通过 [`Self::trimmed_display_id`] 比较。
    #[prost(string, tag = "1")]
    pub display_id_nul: String,
    #[prost(uint32, tag = "1001")]
    pub max_target_bitrate_kbps: u32,
    #[prost(uint32, tag = "1002")]
    pub target_fps: u32,
    #[prost(int64, tag = "1003")]
    pub clock_offset_ms: i64,
    #[prost(uint64, tag = "1004")]
    pub last_frame_pc_ts_ms: u64,
    #[prost(uint32, tag = "1005")]
    pub decode_or_net_ms: u32,
    #[prost(int64, tag = "1007")]
    pub adjusted_ts_delta_ms: i64,
    #[prost(uint32, tag = "1008")]
    pub width: u32,
    #[prost(uint32, tag = "1009")]
    pub height: u32,
    #[prost(int32, tag = "1010")]
    pub codec: i32,
}

impl DisplayStreamStat {
    /// 剥离头显回报 `display_id` 末尾实测携带的 `\0` 字节。
    pub fn trimmed_display_id(&self) -> &str {
        self.display_id_nul.trim_end_matches('\0')
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message, serde::Serialize, serde::Deserialize)]
pub struct UpdateDesktopStreamingStatisticsEvent {
    #[prost(uint32, tag = "1")]
    pub total_rx_bitrate_kbps: u32,
    #[prost(uint32, tag = "2")]
    pub fps: u32,
    #[prost(int64, tag = "3")]
    pub clock_offset_ms: i64,
    #[prost(uint32, tag = "5")]
    pub latency_or_decode_ms: u32,
    #[prost(int64, tag = "7")]
    pub adjusted_ts_delta_ms: i64,
    #[prost(message, repeated, tag = "8")]
    pub display_stats: Vec<DisplayStreamStat>,
    #[prost(uint32, tag = "9")]
    pub active_flag_or_version: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MotionEvent {
    #[prost(uint64, tag = "101")]
    pub hmd_timestamp_ms: u64,
    #[prost(string, tag = "102")]
    pub display_id: String,
    #[prost(int32, tag = "201")]
    pub source_or_tool_type: i32,
    #[prost(int32, tag = "202")]
    pub action: i32,
    #[prost(float, tag = "203")]
    pub norm_x: f32,
    #[prost(float, tag = "204")]
    pub norm_y: f32,
    #[prost(int32, tag = "301")]
    pub axis_type: i32,
    #[prost(int32, tag = "302")]
    pub axis_value: i32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct MouseCursorStyleEvent {
    #[prost(int32, tag = "1")]
    pub cursor_style: i32,
}

impl MouseCursorStyleEvent {
    pub const fn from_style(style: MouseCursorStyle) -> Self {
        Self {
            cursor_style: style.as_i32(),
        }
    }

    pub const fn style(&self) -> Option<MouseCursorStyle> {
        MouseCursorStyle::from_i32(self.cursor_style)
    }
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct LaunchSteamVrRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
}

/// 关键 tag 陷阱：此处 `RpcResult` 在 `tag 201` 而非 `102`！
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct LaunchSteamVrResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "201")]
    pub result: Option<RpcResult>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct StartSteamVrStreamingRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct StartSteamVrStreamingResponse {
    #[prost(string, tag = "101")]
    pub request_id: String,
    #[prost(message, optional, tag = "102")]
    pub result: Option<RpcResult>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct UpdateSteamVrAppEvent {
    #[prost(int32, tag = "101")]
    pub state_or_valid: i32,
    #[prost(string, tag = "201")]
    pub app_title: String,
    #[prost(string, tag = "202")]
    pub app_key: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ChangeBodyTrackingStateEvent {
    #[prost(uint32, tag = "1")]
    pub enabled: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ChangeHandTrackingStateEvent {
    #[prost(uint32, tag = "1")]
    pub enabled: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ChangeFaceTrackingStateEvent {
    #[prost(uint32, tag = "1")]
    pub enabled: u32,
    #[prost(uint32, tag = "2")]
    pub face_tracking_mode: u32,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct StreamingDebugOptionsEvent {
    #[prost(int32, tag = "1")]
    pub mode: i32,
    #[prost(uint64, tag = "6")]
    pub pc_uptime_ms: u64,
}
