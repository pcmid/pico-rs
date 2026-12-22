use crate::input::MouseCursorStyle;

use super::auth_events::DisplayStreamingParam;
use super::common_and_handshake::{
    DEFAULT_PCM_BIT_DEPTH, DEFAULT_PCM_CHANNELS, DEFAULT_PCM_SAMPLE_RATE, RpcResult,
};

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
pub struct StopSteamVrStreamingRequest {
    #[prost(string, tag = "101")]
    pub request_id: String,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct StopSteamVrStreamingResponse {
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
