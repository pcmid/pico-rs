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

pub const HMD_MOUSE_SCROLL_KEYCODE: i32 = 0;
pub const MOUSE_MOVE_KEYCODE: i32 = 100;
pub const MOUSE_WHEEL_KEYCODE: i32 = 101;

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
