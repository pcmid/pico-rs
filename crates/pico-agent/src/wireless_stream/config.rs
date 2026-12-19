use std::os::unix::io::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

use pico_ipc::control::{
    ActiveStreamingMode, StreamingSettings, VideoCodecCapability, VrCodecPreference,
};
use pico_protocol::messages::VideoCodecKind;

use crate::desktop_capture::{CapturedDesktopFrame, DesktopCaptureConfig, DesktopCaptureSource};
use crate::gpu_vulkan::VulkanGpuContext;
use crate::video_encoder::VideoCodecProfile;

pub const ET_AADT_HIGH_RES_THRESHOLD: u32 = 3000;

/// VR 双目编码表面尺寸缩放与预扭曲策略。
///
/// - [`Self::EtAadt`]（生产默认）：按头显 `31x31` 双段 ET-AADT 展开网格的分段线性逆变换执行 GPU 正向预压缩；
///   有效压缩尺寸 `effective` 在 `src < 3000` 时取 `src / 2`（如 `2208 -> 1104`），
///   在 `src >= 3000` 时取 `src * 5 / 12`（如 `3120 -> 1300`、`3480 -> 1450`）；
///   硬件编码表面尺寸 `coded` 按官方 `AlignValue(effective, 64)` 向上取 64 的整数倍（如 `1104 -> 1152`、`1300 -> 1344`），
///   左上角 `effective_w × effective_h` 填入预压缩画面，右侧与底部填充黑边，由头显 `InitPreviewModule` 按 `effective / coded` 精确裁出；
/// - [`Self::LinearDirect`]：`coded == src` 1:1 直线编码（供不启用网格预压缩的基准测试使用）；
/// - [`Self::ScaledHalfLinear`]：`src -> src / 2` 线性缩放编码（不做非线性网格预压缩）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VrEncodeScalingMode {
    #[default]
    EtAadt,
    LinearDirect,
    ScaledHalfLinear,
}

const fn clamp_even_64(v: u32) -> u32 {
    let floored = if v < 64 { 64 } else { v };
    floored & !1
}

const fn align_up_64_min_320(raw: u32) -> u32 {
    let aligned = raw.saturating_add(63) & !63;
    if aligned < 320 { 320 } else { aligned }
}

impl VrEncodeScalingMode {
    pub const fn is_et_aadt_large_tier(src_width: u32) -> bool {
        src_width >= ET_AADT_HIGH_RES_THRESHOLD
    }

    pub const fn compute_effective_extent(self, src_width: u32, src_height: u32) -> (u32, u32) {
        match self {
            Self::EtAadt => {
                let large = Self::is_et_aadt_large_tier(src_width);
                let raw_w = if large {
                    src_width.saturating_mul(5) / 12
                } else {
                    src_width / 2
                };
                let raw_h = if large {
                    src_height.saturating_mul(5) / 12
                } else {
                    src_height / 2
                };
                (clamp_even_64(raw_w), clamp_even_64(raw_h))
            }
            Self::LinearDirect => (clamp_even_64(src_width), clamp_even_64(src_height)),
            Self::ScaledHalfLinear => (clamp_even_64(src_width / 2), clamp_even_64(src_height / 2)),
        }
    }

    pub const fn compute_coded_extent(self, src_width: u32, src_height: u32) -> (u32, u32) {
        match self {
            Self::EtAadt => {
                let (eff_w, eff_h) = self.compute_effective_extent(src_width, src_height);
                (align_up_64_min_320(eff_w), align_up_64_min_320(eff_h))
            }
            Self::LinearDirect => (clamp_even_64(src_width), clamp_even_64(src_height)),
            Self::ScaledHalfLinear => (clamp_even_64(src_width / 2), clamp_even_64(src_height / 2)),
        }
    }
}

/// VR 双目编码会话配置（用于会话协商与编码器初始化）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VrStereoEncodeConfig {
    pub src_eye_width: u32,
    pub src_eye_height: u32,
    pub scaling_mode: VrEncodeScalingMode,
    pub preferred_codec: VideoCodecProfile,
    pub total_bitrate_mbps: u32,
    pub refresh_rate: u32,
}

impl Default for VrStereoEncodeConfig {
    fn default() -> Self {
        Self {
            src_eye_width: 1920,
            src_eye_height: 1920,
            scaling_mode: VrEncodeScalingMode::EtAadt,
            preferred_codec: VideoCodecProfile::H264,
            total_bitrate_mbps: 60,
            refresh_rate: 90,
        }
    }
}

impl VrStereoEncodeConfig {
    /// 从 `StreamingSettings` 派生 VR 双目编码会话配置（单眼分辨率、目标总码率与首选编码格式）。
    pub fn from_streaming_settings(
        settings: &StreamingSettings,
        scaling_mode: VrEncodeScalingMode,
        refresh_rate: u32,
    ) -> Self {
        let (eye_w, eye_h) = settings.game_resolution.eye_extent();
        let preferred_codec = match settings.game_codec {
            VrCodecPreference::Avc => VideoCodecProfile::H264,
            VrCodecPreference::Hevc => VideoCodecProfile::Hevc8Bit,
            VrCodecPreference::Hevc10Bit => VideoCodecProfile::Hevc10Bit,
            // 当前硬件编码主后端覆盖 H.264 / HEVC 8-bit / HEVC 10-bit；AV1 请求先安全回退 HEVC 8-bit
            VrCodecPreference::Av1 => VideoCodecProfile::Hevc8Bit,
        };
        Self {
            src_eye_width: eye_w,
            src_eye_height: eye_h,
            scaling_mode,
            preferred_codec,
            total_bitrate_mbps: u32::from(settings.active_game_bitrate_mbps()),
            refresh_rate: refresh_rate.max(60),
        }
    }

    pub const fn effective_eye_extent(&self) -> (u32, u32) {
        self.scaling_mode
            .compute_effective_extent(self.src_eye_width, self.src_eye_height)
    }

    pub const fn coded_eye_extent(&self) -> (u32, u32) {
        self.scaling_mode
            .compute_coded_extent(self.src_eye_width, self.src_eye_height)
    }

    pub const fn per_eye_bitrate_kbps(&self) -> u32 {
        let mbps = if self.total_bitrate_mbps < 4 {
            4
        } else {
            self.total_bitrate_mbps
        };
        (mbps * 1024) / 2
    }
}

/// 结合宿主已探测编码能力列表安全协商目标 `VideoCodecProfile`（不支持 10-bit 或 AV1 时优雅回退）。
pub fn resolve_codec_profile_with_capabilities(
    supported: &[VideoCodecCapability],
    preferred: VideoCodecProfile,
) -> Option<VideoCodecProfile> {
    let has_h264 = supported.contains(&VideoCodecCapability::H264);
    let has_hevc = supported.contains(&VideoCodecCapability::Hevc);
    let has_hevc10 = supported.contains(&VideoCodecCapability::Hevc10Bit);
    match preferred {
        VideoCodecProfile::Hevc10Bit => {
            if has_hevc10 {
                Some(VideoCodecProfile::Hevc10Bit)
            } else if has_hevc {
                Some(VideoCodecProfile::Hevc8Bit)
            } else if has_h264 {
                Some(VideoCodecProfile::H264)
            } else {
                None
            }
        }
        VideoCodecProfile::Hevc8Bit => {
            if has_hevc {
                Some(VideoCodecProfile::Hevc8Bit)
            } else if has_h264 {
                Some(VideoCodecProfile::H264)
            } else {
                None
            }
        }
        VideoCodecProfile::H264 => {
            if has_h264 {
                Some(VideoCodecProfile::H264)
            } else if has_hevc {
                Some(VideoCodecProfile::Hevc8Bit)
            } else {
                None
            }
        }
    }
}

/// 解析本机 GPU 实际支持的 Vulkan Video 编码格式（优先使用期望格式，不支持 10-bit Main10/P010 时
/// 安全退回 8-bit HEVC，不支持 8-bit HEVC 时退回 H.264）。
pub fn resolve_supported_codec_profile(
    gpu_ctx: &VulkanGpuContext,
    preferred: VideoCodecProfile,
) -> Option<VideoCodecProfile> {
    let supports_h265_10 = gpu_ctx.supports_vulkan_video_h265_10bit();
    let supports_h265_8 = gpu_ctx.supports_vulkan_video_h265();
    let supports_h264 = gpu_ctx.supports_vulkan_video_h264();
    match preferred {
        VideoCodecProfile::Hevc10Bit => {
            if supports_h265_10 {
                Some(VideoCodecProfile::Hevc10Bit)
            } else if supports_h265_8 {
                Some(VideoCodecProfile::Hevc8Bit)
            } else if supports_h264 {
                Some(VideoCodecProfile::H264)
            } else {
                None
            }
        }
        VideoCodecProfile::Hevc8Bit => {
            if supports_h265_8 {
                Some(VideoCodecProfile::Hevc8Bit)
            } else if supports_h264 {
                Some(VideoCodecProfile::H264)
            } else {
                None
            }
        }
        VideoCodecProfile::H264 => {
            if supports_h264 {
                Some(VideoCodecProfile::H264)
            } else if supports_h265_8 {
                Some(VideoCodecProfile::Hevc8Bit)
            } else {
                None
            }
        }
    }
}

/// 综合 Vulkan GPU 上下文与探测到的 8/10-bit 编码能力，对期望 `VideoCodecProfile` 执行安全协商与回退。
pub fn resolve_supported_codec_profile_for_host(
    gpu_ctx: Option<&VulkanGpuContext>,
    supported_caps: &[VideoCodecCapability],
    preferred: VideoCodecProfile,
) -> VideoCodecProfile {
    let cap_filtered = if supported_caps.is_empty() {
        preferred
    } else {
        resolve_codec_profile_with_capabilities(supported_caps, preferred).unwrap_or(preferred)
    };
    gpu_ctx
        .and_then(|ctx| resolve_supported_codec_profile(ctx, cap_filtered))
        .unwrap_or(cap_filtered)
}

pub const fn codec_profile_to_wire_kind(profile: VideoCodecProfile) -> VideoCodecKind {
    match profile {
        VideoCodecProfile::H264 => VideoCodecKind::Avc,
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => VideoCodecKind::Hevc,
    }
}

pub const fn codec_profile_wire_name(profile: VideoCodecProfile) -> &'static str {
    match profile {
        VideoCodecProfile::H264 => "avc",
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => "hevc",
    }
}

pub const fn codec_profile_display_name(profile: VideoCodecProfile) -> &'static str {
    match profile {
        VideoCodecProfile::H264 => "H.264",
        VideoCodecProfile::Hevc8Bit => "HEVC",
        VideoCodecProfile::Hevc10Bit => "HEVC 10-bit",
    }
}

/// 编码推流线程回传给 `DaemonCore` 的实时推流遥测快照。
#[derive(Clone, Debug, PartialEq)]
pub struct WirelessStreamTelemetryUpdate {
    pub mode: ActiveStreamingMode,
    pub display_id: Option<String>,
    pub encoder_backend: String,
    pub codec_name: String,
    pub visible_width: u32,
    pub visible_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub active_video_tracks: u32,
    pub push_fps: f32,
    pub push_bitrate_kbps: u32,
    pub target_bitrate_kbps: u32,
    pub pushed_frame_count: u64,
}

/// 可插拔桌面帧提供者：生产环境直接包装 `DesktopCaptureSource::open_auto` /
/// `open_wayland_output` / `open_pipewire_node`，
/// 隔离集成测试可通过工厂注入确定性测试画面驱动真实 GPU 编码全链路。
pub trait DesktopFrameProvider: Send + 'static {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String>;

    /// 通知帧源当前需要尽快产出一帧（例如收到按需 IDR 请求或分辨率/帧率更新后）。
    fn notify_frame_needed(&mut self, _visible_width: u32, _visible_height: u32) {}

    /// 动态切换桌面视频采集是否内嵌系统光标（`PCHActive` 态 B 关闭以消除重影双光标，态 A 恢复）。
    fn set_paint_cursors(&mut self, _paint_cursors: bool) {}
}

pub type DesktopFrameProviderFactory = Arc<
    dyn Fn(&Arc<VulkanGpuContext>, u32, u32) -> Result<Box<dyn DesktopFrameProvider>, String>
        + Send
        + Sync,
>;

/// Real desktop capture source specification for `DesktopWirelessWorker` when no test
/// `DesktopFrameProviderFactory` is injected.
pub enum DesktopWorkerCaptureSource {
    /// Physical desktop capture: automatic Tier 1 -> Tier 2 -> Tier 3 selection.
    Auto(DesktopCaptureConfig),
    /// Standard compositor headless virtual output: strict `connector_name` match on Tier 1/2 only.
    WaylandVirtualOutput(DesktopCaptureConfig),
    /// Standard XDG Desktop Portal `ScreenCast` `VIRTUAL` PipeWire stream node (zero-copy DMA-BUF).
    PortalVirtualPipeWire {
        node_id: u32,
        pw_fd: OwnedFd,
        cursor_observer: Option<crate::cursor_style::CursorObserver>,
    },
}

pub(super) struct RealDesktopCaptureProvider {
    pub(super) source: DesktopCaptureSource,
}

impl DesktopFrameProvider for RealDesktopCaptureProvider {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String> {
        self.source
            .capture_next_frame(timeout)
            .map_err(|err| err.to_string())
    }

    fn set_paint_cursors(&mut self, paint_cursors: bool) {
        self.source.set_paint_cursors(paint_cursors);
    }
}

/// VR 双目消费完成后归还给 `DaemonCore` 回收 Swapchain 槽位的回报消息。
#[derive(Clone, Debug)]
pub struct CompletedOpenXrConsume {
    pub session_id: u64,
    pub in_flight_slots: Vec<(u64, u32)>,
}
