use super::common_and_handshake::{
    HMD_MOUSE_SCROLL_KEYCODE, InputDeviceType, MOUSE_MOVE_KEYCODE, MOUSE_WHEEL_KEYCODE, RpcResult,
};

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
    #[prost(float, tag = "3")]
    pub z: f32,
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
            relative: Some(Point2D {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            }),
            absolute: Some(Point2D {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            }),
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
            relative: Some(Point2D {
                x: dx,
                y: dy,
                z: 0.0,
            }),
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
                z: 0.0,
            }),
            absolute: Some(Point2D {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            }),
        }
    }

    /// Construct an `HMD -> PC` mouse wheel scroll event (`keycode = 0`, `relative.z = 0.0`,
    /// `absolute = (hscroll, vscroll, 0.0)`).
    pub fn hmd_mouse_scroll(norm_x: f32, norm_y: f32, hscroll: f32, vscroll: f32) -> Self {
        Self {
            device_type: InputDeviceType::Mouse.as_i32(),
            keycode: HMD_MOUSE_SCROLL_KEYCODE,
            down: false,
            relative: Some(Point2D {
                x: norm_x,
                y: norm_y,
                z: 0.0,
            }),
            absolute: Some(Point2D {
                x: hscroll,
                y: vscroll,
                z: 0.0,
            }),
        }
    }

    /// Construct an `HMD -> PC` touchpad scroll event (`keycode = 0`, `relative.z = 1.0`,
    /// `absolute = (hscroll_px, vscroll_px, 0.0)`).
    pub fn hmd_touchpad_scroll(norm_x: f32, norm_y: f32, delta_x: f32, delta_y: f32) -> Self {
        Self {
            device_type: InputDeviceType::Mouse.as_i32(),
            keycode: HMD_MOUSE_SCROLL_KEYCODE,
            down: false,
            relative: Some(Point2D {
                x: norm_x,
                y: norm_y,
                z: 1.0,
            }),
            absolute: Some(Point2D {
                x: delta_x,
                y: delta_y,
                z: 0.0,
            }),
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
