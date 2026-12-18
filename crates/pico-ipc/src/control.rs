use std::net::Ipv4Addr;

use bytes::{BufMut, Bytes, BytesMut};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::IpcError;
pub use crate::i18n::{
    UiLanguagePreference, UiLocale, contains_cjk, parse_posix_locale_tag,
    resolve_locale_from_env_lookup, resolve_system_locale,
};
pub use crate::scm_rights::MAX_IPC_FRAME_LEN;
use crate::time::WallUnixMs;
use crate::version::IpcVersion;

// 重导出串流参数类型、纯换算/校验函数与机型友好名映射，使 `pico-gui` 无需直接依赖 `pico-protocol`。
pub use pico_protocol::config::{
    AudioOutputMode, COLOR_MODE_NONE_LINKED_UI_GAMMA, ChromaHistoryColor, ColorMode,
    DEFAULT_AUDIO_MIC_VOLUME_PCT, FaceTrackingPreset, MAX_AUDIO_MIC_VOLUME_PCT,
    MAX_VR_BITRATE_AVC_HIGH_MBPS, MAX_VR_BITRATE_STANDARD_MBPS, MIN_VR_BITRATE_MBPS,
    OpenXrRuntimeChoice, StreamingSettings, VerificationMode, VirtualDisplayDesc,
    VrBitrateByPreset, VrCodecPreference, VrResolutionPreset, VstChromaKey,
    clamp_audio_mic_volume_pct, clamp_desktop_mipmap_bias, clamp_vr_bitrate_mbps,
    controller_sensitivity_ui_to_wire, controller_sensitivity_wire_to_ui, gamma_ui_to_wire,
    gamma_wire_to_ui, max_vr_bitrate_mbps, sharpen_ui_pct_to_wire, sharpen_wire_to_ui_pct,
    validate_audio_mic_volume_pct, validate_vr_bitrate_mbps,
};
pub use pico_protocol::device::friendly_headset_name;

// =============================================================================
// 跨显卡、跨 Wayland 合成器的运行时标准能力上报结构
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum VideoEncoderBackendKind {
    VulkanVideo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum VideoCodecCapability {
    H264,
    Hevc,
    Hevc10Bit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoAndMemoryCapabilities {
    pub available_encoder_backends: Vec<VideoEncoderBackendKind>,
    pub supported_codecs: Vec<VideoCodecCapability>,
    pub vulkan_external_memory_dma_buf: bool,
    pub vulkan_external_memory_opaque_fd: bool,
    pub vulkan_external_semaphore_fd: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopPortalCapabilities {
    pub screencast_monitor_source: bool,
    pub screencast_window_source: bool,
    pub screencast_virtual_source: bool,
    pub screencast_multi_stream: bool,
    pub remote_desktop_control: bool,
    #[serde(default)]
    pub evdev_input_capture: bool,
    pub pipewire_audio: bool,
    pub wayland_clipboard: bool,
    #[serde(default)]
    pub wayland_image_copy_capture: bool,
    #[serde(default)]
    pub wayland_wlr_screencopy: bool,
    #[serde(default)]
    pub wayland_virtual_pointer: bool,
    #[serde(default)]
    pub wayland_virtual_keyboard: bool,
    #[serde(default)]
    pub uinput_writable: bool,
    #[serde(default)]
    pub compositor_virtual_output_ipc: bool,
}

impl DesktopPortalCapabilities {
    /// Returns true if the host can inject headset pointer/keyboard input into the desktop
    /// via Wayland virtual input protocols, XDG RemoteDesktop Portal, or writable `/dev/uinput`.
    pub const fn supports_desktop_input_injection(&self) -> bool {
        self.wayland_virtual_pointer
            || self.wayland_virtual_keyboard
            || self.remote_desktop_control
            || self.uinput_writable
    }

    /// Returns true if the host can capture local PC keyboard/mouse input to control the headset
    /// via Linux `/dev/input/event*` (`evdev`) on-demand device capture.
    pub const fn supports_host_input_capture(&self) -> bool {
        self.evdev_input_capture
    }

    /// Returns true if the host supports standard dynamic virtual extended displays
    /// via XDG ScreenCast VIRTUAL source or an unprivileged compositor virtual-output IPC.
    pub const fn supports_virtual_display(&self) -> bool {
        self.screencast_virtual_source || self.compositor_virtual_output_ipc
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectDisplayCapabilities {
    pub wayland_drm_lease_available: bool,
    pub leasable_connector_count: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    pub video_and_memory: VideoAndMemoryCapabilities,
    pub desktop_portal: DesktopPortalCapabilities,
    pub direct_display: DirectDisplayCapabilities,
}

// =============================================================================
// 自包含最新状态快照 DaemonStateView
// =============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingConfirmView {
    pub request_token: u64,
    pub hmd_name: String,
    pub peer_ip: String,
    pub remaining_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedSessionView {
    pub hmd_name: String,
    pub peer_ip: String,
    pub hmd_battery_percent: Option<u8>,
    #[serde(default)]
    pub left_controller_battery_percent: Option<u8>,
    #[serde(default)]
    pub right_controller_battery_percent: Option<u8>,
    #[serde(default)]
    pub is_dp_vr: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionStateView {
    Disconnected,
    HandshakingCh0,
    Ch1Idle,
    AwaitingWirelessConfirm(PendingConfirmView),
    Authorized(AuthorizedSessionView),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConnectPolicyView {
    pub confirm_wireless_connect: bool,
    pub auto_connect: bool,
    pub auto_km_reverse_control: bool,
}

impl Default for HostConnectPolicyView {
    fn default() -> Self {
        Self {
            confirm_wireless_connect: true,
            auto_connect: false,
            auto_km_reverse_control: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredHeadsetView {
    pub service_id: String,
    pub display_name: Option<String>,
    pub peer_ip: String,
    pub tcp_port: u16,
    pub last_seen: WallUnixMs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenXrRuntimeActivationView {
    pub is_pico_active: bool,
    #[serde(default)]
    pub is_steamvr_active: bool,
    #[serde(default)]
    pub preferred_runtime: Option<OpenXrRuntimeChoice>,
    pub active_manifest_path: Option<String>,
    pub can_rollback: bool,
    pub last_error: Option<String>,
    /// 本机探测到的有效 `xrizer` 兼容层目录路径（如 `/opt/xrizer`）；未安装时为 `None`。
    #[serde(default)]
    pub xrizer_detected_path: Option<String>,
    /// 当前磁盘 `openvrpaths.vrpath` 是否已有效指向探测到的 `xrizer` 目录。
    #[serde(default)]
    pub is_xrizer_active: bool,
    /// 当前磁盘 `openvrpaths.vrpath` 中 `runtime[0]` 指向的路径（文件缺失或未配置时为 `None`）。
    #[serde(default)]
    pub openvr_active_runtime_path: Option<String>,
    /// 是否存在尚未还原的 `pico-rs` OpenVR 接管残留（例如 `.pico-rs-backup` 仍存在，
    /// 或 `openvrpaths.vrpath` 仍指向此前接管写入的 `xrizer` 路径——即便 `xrizer` 现已卸载）。
    #[serde(default)]
    pub has_pending_openvr_restore: bool,
}

impl OpenXrRuntimeActivationView {
    pub const fn is_choice_disabled(&self, choice: OpenXrRuntimeChoice) -> bool {
        matches!(choice, OpenXrRuntimeChoice::SteamXr) && !self.can_rollback
    }

    pub const fn effective_active_or_preferred(&self) -> Option<OpenXrRuntimeChoice> {
        match self.preferred_runtime {
            Some(c) => {
                if !self.is_pico_active && !self.is_steamvr_active && self.is_choice_disabled(c) {
                    None
                } else {
                    Some(c)
                }
            }
            None => {
                if self.is_pico_active {
                    Some(OpenXrRuntimeChoice::OpenXr)
                } else if self.is_steamvr_active {
                    Some(OpenXrRuntimeChoice::SteamXr)
                } else {
                    None
                }
            }
        }
    }

    pub const fn is_unconfigured_display(&self, online: bool) -> bool {
        online && self.effective_active_or_preferred().is_none()
    }

    pub const fn is_choice_selected(&self, online: bool, choice: OpenXrRuntimeChoice) -> bool {
        if self.is_choice_disabled(choice) || self.is_unconfigured_display(online) {
            return false;
        }
        if !online {
            let fallback = match self.preferred_runtime {
                Some(c) => c,
                None => OpenXrRuntimeChoice::SteamXr,
            };
            matches!(
                (fallback, choice),
                (OpenXrRuntimeChoice::OpenXr, OpenXrRuntimeChoice::OpenXr)
                    | (OpenXrRuntimeChoice::SteamXr, OpenXrRuntimeChoice::SteamXr)
            )
        } else {
            matches!(
                (self.effective_active_or_preferred(), choice),
                (
                    Some(OpenXrRuntimeChoice::OpenXr),
                    OpenXrRuntimeChoice::OpenXr
                ) | (
                    Some(OpenXrRuntimeChoice::SteamXr),
                    OpenXrRuntimeChoice::SteamXr
                )
            )
        }
    }

    pub const fn is_choice_unchanged(&self, choice: OpenXrRuntimeChoice) -> bool {
        match (self.preferred_runtime, choice) {
            (Some(OpenXrRuntimeChoice::OpenXr), OpenXrRuntimeChoice::OpenXr) => {
                self.is_pico_active
                    && (self.xrizer_detected_path.is_none() || self.is_xrizer_active)
            }
            (Some(OpenXrRuntimeChoice::SteamXr), OpenXrRuntimeChoice::SteamXr) => {
                !self.is_pico_active
                    && self.is_steamvr_active
                    && !self.is_xrizer_active
                    && !self.has_pending_openvr_restore
            }
            _ => false,
        }
    }

    pub const fn mismatch_repair_target(&self, online: bool) -> Option<OpenXrRuntimeChoice> {
        if !online {
            return None;
        }
        match self.preferred_runtime {
            None => None,
            Some(OpenXrRuntimeChoice::OpenXr) => {
                if self.is_pico_active
                    && (self.xrizer_detected_path.is_none() || self.is_xrizer_active)
                {
                    None
                } else {
                    Some(OpenXrRuntimeChoice::OpenXr)
                }
            }
            Some(OpenXrRuntimeChoice::SteamXr) => {
                if self.is_pico_active {
                    if self.can_rollback {
                        Some(OpenXrRuntimeChoice::SteamXr)
                    } else {
                        Some(OpenXrRuntimeChoice::OpenXr)
                    }
                } else if (!self.is_steamvr_active
                    || self.is_xrizer_active
                    || self.has_pending_openvr_restore)
                    && self.can_rollback
                {
                    Some(OpenXrRuntimeChoice::SteamXr)
                } else {
                    None
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TrackingTelemetryView {
    pub session_generation: u64,
    pub hmd_online: bool,
    pub hmd_position: [f32; 3],
    pub hmd_orientation: [f32; 4],
    pub left_controller_online: bool,
    pub right_controller_online: bool,
    pub tracking_hz: f32,
    pub published_pose_count: u64,
    pub rtt_us: u64,
    pub ntp_offset_ns: i64,
    #[serde(default)]
    pub aligned_offset_ns: i64,
    #[serde(default)]
    pub residual_offset_ns: i64,
    #[serde(default)]
    pub clock_synced: bool,
    #[serde(default)]
    pub clock_drift_ns: i64,
    pub hand_tracking_active: bool,
    pub eye_tracking_active: bool,
    #[serde(default)]
    pub face_tracking_active: bool,
}

/// 当前活跃无线出画模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActiveStreamingMode {
    #[default]
    Idle,
    Desktop,
    VrStereo,
}

/// 单路桌面串流屏幕实时参数快照（供已连接页 3 列屏幕参数面板展示）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopDisplayStreamStatView {
    pub display_name: String,
    pub width: u32,
    pub height: u32,
    /// 当前实时推送帧率（fps；超过 1 秒无新帧时自动归零）。
    pub fps: u32,
    /// 协商目标帧率（fps；物理桌面最高 60 Hz，虚拟屏最高 90 Hz）。
    #[serde(default)]
    pub target_fps: u32,
}

/// 无线出画编码、推流速率与 `"PUPB"` UDP 链路探针实时状态快照（经 `pico-ipc` 回流给 `pico-gui`）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamingTelemetryView {
    pub mode: ActiveStreamingMode,
    /// 活跃视频编码后端名（例如 `"Vulkan Video"`），空闲时为空。
    pub encoder_backend: String,
    /// 活跃视频编码格式名（例如 `"HEVC"` / `"H.264"`），空闲时为空。
    pub codec_name: String,
    /// 可见分辨率（桌面为单屏可视尺寸；VR 为单眼逻辑渲染尺寸）。
    pub visible_width: u32,
    pub visible_height: u32,
    /// 编码表面分辨率（桌面高度按 64 像素对齐；VR 为单眼编码表面尺寸）。
    pub coded_width: u32,
    pub coded_height: u32,
    /// 活跃视频轨数量（桌面单屏 1 / 双屏 2；VR 双目 2；空闲 0）。
    pub active_video_tracks: u32,
    /// 实际推送帧率（fps；VR 为双目帧对每秒数；超过 1 秒无新帧自动衰减归零）。
    pub push_fps: f32,
    /// 协商目标帧率（fps；物理桌面最高 60 Hz，虚拟屏最高 90 Hz，VR 为目标刷新率）。
    #[serde(default)]
    pub target_fps: u32,
    /// 头显上报的实际接收/渲染帧率（来自 `UpdateDesktopStreamingStatisticsEvent.fps`）。
    #[serde(default)]
    pub hmd_reported_fps: u32,
    /// 实际推送码率（kbps；超过 1 秒无新帧自动衰减归零）。
    pub push_bitrate_kbps: u32,
    /// 协商目标总码率（kbps）。
    pub target_bitrate_kbps: u32,
    /// 本轮会话已推送帧计数。
    pub pushed_frame_count: u64,
    /// `"PUPB"` 单播 UDP 探针最新往返时延（微秒）。
    pub udp_probe_rtt_us: u64,
    /// `"PUPB"` 单播 UDP 探针下行丢包率（`0.0..=1.0`）。
    pub udp_probe_loss_ratio: f32,
    /// `"PUPB"` 探针当前是否处于活跃收发状态。
    pub udp_probe_active: bool,
    /// 桌面串流活跃态各路显示器参数列表（最多 3 路，供已连接页 3 列屏幕参数面板展示）。
    #[serde(default)]
    pub desktop_displays: Vec<DesktopDisplayStreamStatView>,
    /// 自动码率（ABR）当前是否处于活跃调节态（`autoBitrate` 开启且正在低于上限调码率）。
    #[serde(default)]
    pub abr_active: bool,
    /// 自动码率（ABR）当前参考的用户设定/协商码率上限（kbps）。
    #[serde(default)]
    pub abr_ceiling_bitrate_kbps: u32,
    /// 最近一次上报给 `autoRatePanel` 的实测吞吐占比（`rx_kbps / ceiling_kbps`）。
    #[serde(default)]
    pub abr_qos_ratio: f64,
    /// 头显上报的有线链路带宽/规格（来自 `DesktopStreamingHmdEvent.usb_type` / `usb_speed`）。
    #[serde(default)]
    pub wired_bandwidth: Option<String>,
    /// 头显上报的 Wi-Fi 频段（来自 `DesktopStreamingHmdEvent.wireless_frequency`，如 `"5 GHz"` / `"6 GHz"`）。
    #[serde(default)]
    pub wifi_band: Option<String>,
    /// 头显上报的 Wi-Fi 信道（来自 `DesktopStreamingHmdEvent.wireless_channel`）。
    #[serde(default)]
    pub wifi_channel: Option<String>,
    /// 头显上报的无线连接速率（来自 `DesktopStreamingHmdEvent.wireless_speed`，如 `"1200 Mbps"`）。
    #[serde(default)]
    pub wifi_link_speed: Option<String>,
    /// 头显上报的无线信号强度（dBm，解析自 `DesktopStreamingHmdEvent.wireless_rssi`）。
    #[serde(default)]
    pub wifi_rssi_dbm: Option<i32>,
    /// 头显上报的无线信号强度原始文本（非标准整数 dBm 时兜底展示）。
    #[serde(default)]
    pub wifi_rssi_raw: Option<String>,
}

/// Real-time PC-to-HMD host input capture (PCH) read-only state snapshot exposed over `pico-ipc`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInputCaptureStateView {
    /// Selected runtime host capture backend name, if initialized.
    #[serde(default)]
    pub backend_name: Option<String>,
}

/// Runtime standard dynamic virtual extended display state snapshot exposed over `pico-ipc`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualDisplayStateView {
    /// Whether standard dynamic virtual extended display creation is supported and ready.
    pub available: bool,
    /// Active standard virtual display backend name when available; `None` when unsupported.
    #[serde(default)]
    pub backend_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DaemonStateView {
    pub revision: u64,
    pub manual_detect_endpoint: Option<String>,
    pub connection_state: ConnectionStateView,
    pub disconnect_enabled: bool,
    pub streaming_settings: StreamingSettings,
    pub connect_policy: HostConnectPolicyView,
    pub discovered_headsets: Vec<DiscoveredHeadsetView>,
    pub openxr_active_sessions: u32,
    pub host_capabilities: HostCapabilities,
    #[serde(default)]
    pub host_gpu_name: Option<String>,
    #[serde(default)]
    pub openxr_runtime: OpenXrRuntimeActivationView,
    #[serde(default)]
    pub tracking_telemetry: TrackingTelemetryView,
    #[serde(default)]
    pub streaming_telemetry: StreamingTelemetryView,
    #[serde(default)]
    pub ui_language: UiLanguagePreference,
    #[serde(default)]
    pub host_input_capture: HostInputCaptureStateView,
    #[serde(default)]
    pub virtual_display: VirtualDisplayStateView,
}

impl Default for DaemonStateView {
    fn default() -> Self {
        Self {
            revision: 0,
            manual_detect_endpoint: None,
            connection_state: ConnectionStateView::Disconnected,
            disconnect_enabled: false,
            streaming_settings: StreamingSettings::default(),
            connect_policy: HostConnectPolicyView::default(),
            discovered_headsets: Vec::new(),
            openxr_active_sessions: 0,
            host_capabilities: HostCapabilities::default(),
            host_gpu_name: None,
            openxr_runtime: OpenXrRuntimeActivationView::default(),
            tracking_telemetry: TrackingTelemetryView::default(),
            streaming_telemetry: StreamingTelemetryView::default(),
            ui_language: UiLanguagePreference::default(),
            host_input_capture: HostInputCaptureStateView::default(),
            virtual_display: VirtualDisplayStateView::default(),
        }
    }
}

// =============================================================================
// 双工控制命令与物理分道的独立诊断帧
// =============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlHandshake {
    pub client_version: IpcVersion,
    #[serde(default)]
    pub initial_log_level: DiagnosticLogLevel,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControlHandshakeAck {
    pub negotiated_version: IpcVersion,
    pub initial_state: DaemonStateView,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlCommand {
    UpdateStreamingSettings(StreamingSettings),
    UpdateConnectPolicy {
        confirm_wireless_connect: bool,
        auto_connect: bool,
        auto_km_reverse_control: bool,
    },
    RespondWirelessConfirm {
        request_token: u64,
        accept: bool,
    },
    DisconnectActiveSession,
    SetLogLevel {
        min_level: DiagnosticLogLevel,
    },
    ConnectManualPeer {
        peer_ip: String,
        peer_port: Option<u16>,
    },
    SetSystemOpenXrRuntime {
        activate_pico: bool,
    },
    /// Synchronize UI language preference to `pico-agent` (persisted and applied to system tray).
    SetUiLanguage(UiLanguagePreference),
    /// Request graceful `pico-agent` shutdown with exit code 0 after flushing IPC response.
    ShutdownAgent,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlClientMessage {
    Handshake(ControlHandshake),
    Request {
        request_id: u64,
        command: ControlCommand,
    },
    Detach,
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum DiagnosticLogLevel {
    Trace,
    Debug,
    Info,
    #[default]
    Warn,
    Error,
}

impl DiagnosticLogLevel {
    /// 返回从最详尽 (`Trace = 0`) 到最严重 (`Error = 4`) 的单调严重程度值。
    pub const fn severity(self) -> u8 {
        match self {
            Self::Trace => 0,
            Self::Debug => 1,
            Self::Info => 2,
            Self::Warn => 3,
            Self::Error => 4,
        }
    }

    /// 判断当前订阅最低严重级别 `self` 是否放行 `event_level` 日志事件。
    ///
    /// 例如订阅阈值为 `Warn` 时放行 `Warn`/`Error`；为 `Trace` 时放行全部级别。
    pub const fn allows(self, event_level: Self) -> bool {
        event_level.severity() >= self.severity()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticLogEntry {
    pub timestamp: WallUnixMs,
    pub level: DiagnosticLogLevel,
    pub target: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DiagnosticFrame {
    LogBatch {
        dropped_logs: u64,
        entries: Vec<DiagnosticLogEntry>,
    },
    LinkTelemetry {
        timestamp: WallUnixMs,
        rtt_us: u64,
        rx_kbps: u32,
    },
    TrackingTelemetry {
        timestamp: WallUnixMs,
        telemetry: TrackingTelemetryView,
    },
    StreamingTelemetry {
        timestamp: WallUnixMs,
        telemetry: Box<StreamingTelemetryView>,
    },
}

impl DiagnosticFrame {
    /// 构造携带单条日志与本批前新增丢弃计数的日志诊断帧。
    pub fn single_log(dropped_logs: u64, entry: DiagnosticLogEntry) -> Self {
        Self::LogBatch {
            dropped_logs,
            entries: vec![entry],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlServerMessage {
    HandshakeAck(Box<ControlHandshakeAck>),
    StateSnapshot(Box<DaemonStateView>),
    Response {
        request_id: u64,
        result: Result<(), String>,
    },
    Diagnostic(DiagnosticFrame),
}

// =============================================================================
// `gui.sock` 统一 `[payload_len: u32 BE][UTF-8 JSON]` 分帧编解码与输入校验纯函数
// =============================================================================

/// 将控制面消息编码为 `[payload_len: u32 BE][UTF-8 JSON bytes]` 线缆帧。
///
/// 单帧 JSON 负载不得超过 [`MAX_IPC_FRAME_LEN`]（4 MiB）。
pub fn encode_control_frame<T: Serialize>(msg: &T) -> Result<Bytes, IpcError> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_IPC_FRAME_LEN {
        return Err(IpcError::FrameTooLarge {
            len: payload.len(),
            max: MAX_IPC_FRAME_LEN,
        });
    }
    let mut buf = BytesMut::with_capacity(4 + payload.len());
    buf.put_u32(payload.len() as u32);
    buf.put_slice(&payload);
    Ok(buf.freeze())
}

/// 从流式接收缓冲区尝试解码一帧 `[payload_len: u32 BE][UTF-8 JSON bytes]` 控制面消息。
///
/// - 缓冲区不足 4 字节时不消费缓冲区并返回 `Ok(None)`；
/// - 若声明的负载长度超过 [`MAX_IPC_FRAME_LEN`]，立即返回 `Err(IpcError::FrameTooLarge)`；
/// - 若缓冲区不足 `4 + len` 字节，不消费缓冲区并返回 `Ok(None)`；
/// - 若字节足额，则消费本帧并反序列化 JSON。
pub fn try_decode_control_frame<T: DeserializeOwned>(
    buf: &mut BytesMut,
) -> Result<Option<T>, IpcError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if payload_len > MAX_IPC_FRAME_LEN {
        return Err(IpcError::FrameTooLarge {
            len: payload_len,
            max: MAX_IPC_FRAME_LEN,
        });
    }
    let frame_len = 4 + payload_len;
    if buf.len() < frame_len {
        return Ok(None);
    }
    let frame = buf.split_to(frame_len);
    let parsed = serde_json::from_slice(&frame[4..])?;
    Ok(Some(parsed))
}

/// Structured validation error for manual headset IPv4[:port] input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManualPeerEndpointError {
    Empty,
    Ipv6OrExtraColon,
    InvalidIpv4(String),
    EmptyPort,
    InvalidPortFormat(String),
    PortOutOfRange(String),
    ZeroPort,
}

impl std::fmt::Display for ManualPeerEndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => {
                write!(
                    f,
                    "Please enter a headset IPv4 address (e.g. 192.168.1.50 or 192.168.1.50:29345)"
                )
            }
            Self::Ipv6OrExtraColon => {
                write!(
                    f,
                    "Only IPv4 addresses are supported (IPv6 and extra colons are not allowed)"
                )
            }
            Self::InvalidIpv4(raw) => write!(f, "Invalid IPv4 address: {raw}"),
            Self::EmptyPort => write!(f, "Port cannot be empty (valid range: 1..=65535)"),
            Self::InvalidPortFormat(raw) => {
                write!(
                    f,
                    "Invalid port format: {raw} (decimal integer 1..=65535 expected)"
                )
            }
            Self::PortOutOfRange(raw) => {
                write!(f, "Port out of range: {raw} (valid range: 1..=65535)")
            }
            Self::ZeroPort => write!(f, "Port cannot be 0 (valid range: 1..=65535)"),
        }
    }
}

/// Validate and parse a manual headset IPv4[:port] endpoint into a structured error type.
pub fn parse_manual_peer_endpoint_typed(
    input: &str,
) -> Result<(Ipv4Addr, Option<u16>), ManualPeerEndpointError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ManualPeerEndpointError::Empty);
    }

    if let Some((host_part, port_part)) = trimmed.split_once(':') {
        if host_part.starts_with('[') || port_part.contains(':') {
            return Err(ManualPeerEndpointError::Ipv6OrExtraColon);
        }
        let ip = host_part
            .parse::<Ipv4Addr>()
            .map_err(|_| ManualPeerEndpointError::InvalidIpv4(host_part.to_owned()))?;
        if port_part.is_empty() {
            return Err(ManualPeerEndpointError::EmptyPort);
        }
        if !port_part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ManualPeerEndpointError::InvalidPortFormat(
                port_part.to_owned(),
            ));
        }
        let port = port_part
            .parse::<u16>()
            .map_err(|_| ManualPeerEndpointError::PortOutOfRange(port_part.to_owned()))?;
        if port == 0 {
            return Err(ManualPeerEndpointError::ZeroPort);
        }
        Ok((ip, Some(port)))
    } else {
        if trimmed.starts_with('[') || trimmed.ends_with(']') {
            return Err(ManualPeerEndpointError::Ipv6OrExtraColon);
        }
        let ip = trimmed
            .parse::<Ipv4Addr>()
            .map_err(|_| ManualPeerEndpointError::InvalidIpv4(trimmed.to_owned()))?;
        Ok((ip, None))
    }
}

/// Validate and parse a manual headset IPv4 endpoint (`"192.168.1.50"` or `"192.168.1.50:29345"`).
pub fn parse_manual_peer_endpoint(input: &str) -> Result<(Ipv4Addr, Option<u16>), String> {
    parse_manual_peer_endpoint_typed(input).map_err(|err| err.to_string())
}
