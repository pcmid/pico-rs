//! 阶段 2 无线桌面出画与 VR 双目独立通道出画 GPU 编码推流管线。
//!
//! - 严格在已授权的 [`MediaSessionGate`] 世代内运行，任何一帧推流前二次校验世代有效；
//! - 桌面出画：接入 `DesktopCaptureSource` + `FramePreprocessPass`（高度 64 像素向上对齐 + 底部黑边填充，
//!   绝不修改物理显示模式）+ `VulkanVideoBackend`（HEVC 8-bit 无限 GOP，按需 `0xbd 0x01` IDR 不归零 `frame_index`）；
//! - VR 双目出画：消费 `SubmittedOpenXrFrame`，GPU 等待 `SYNC_FD` 后按左右眼独立经
//!   `FramePreprocessPass` + `VulkanVideoBackend` 编码，分别经头显协商的左眼（典型 `Ch 0x05`）与右眼（典型 `Ch 0x07`）
//!   封装 60B 混合端序包头（渲染旋转 `-q`、位置、逐眼注视中心与头显 `CLOCK_MONOTONIC` 纳秒）推送，
//!   左右眼各自独立支持 `0xbd 0x01` 按需 IDR。

use std::collections::VecDeque;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ash::vk;
use bytes::Bytes;
use pico_ipc::control::{
    ActiveStreamingMode, StreamingSettings, VideoCodecCapability, VrCodecPreference,
};
use pico_ipc::time::MonotonicNs;
use pico_protocol::media::{
    VideoFrameHeader, align_hevc_dim_64, encode_video_mux_frame, snap_foveation_uv_for_render_dim,
};
use pico_protocol::messages::VideoCodecKind;
use tokio::sync::{mpsc, watch};

use crate::desktop_capture::{
    CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureConfig, DesktopCaptureSource,
};
use crate::gpu_vulkan::VulkanGpuContext;
use crate::media_gate::MediaSessionGate;
use crate::openxr_ipc::SubmittedOpenXrFrame;
use crate::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessOutputFormat, PreprocessSourceRect,
    PreprocessTextureViewDesc, PreprocessWarpConfig, UploadedCpuImage, VideoColorRange,
};
use crate::protocol_session::{MediaOutboundItem, SendQueueMetrics};
use crate::tracking_ingest::VrRenderPoseSnapshot;
use crate::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};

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

struct RealDesktopCaptureProvider {
    source: DesktopCaptureSource,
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

// =============================================================================
// 桌面无线出画工作线程（HEVC 64px 高度对齐 + 60B 包头 + 按需 0xbd 0x01 IDR）
// =============================================================================

#[derive(Clone, Debug)]
pub struct DesktopStreamWorkerParams {
    pub session_gen: u64,
    pub display_id: String,
    pub is_virtual_display: bool,
    pub hmd_video_channel: u8,
    pub visible_width: u32,
    pub visible_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodecProfile,
    pub active_video_tracks: u32,
    pub capture_config: DesktopCaptureConfig,
}

enum DesktopWorkerCommand {
    Reconfigure {
        visible_width: u32,
        visible_height: u32,
        fps: u32,
        bitrate_kbps: u32,
    },
    /// ABR 在线动态调整码率（不重建会话、不重置帧号、不强制 IDR，平滑生效）。
    UpdateBitrate(u32),
    UpdateOutboundChannel(u8),
    UpdateActiveVideoTracks(u32),
    SetPaintCursors(bool),
}

pub struct DesktopWirelessWorker {
    cmd_tx: std_mpsc::Sender<DesktopWorkerCommand>,
    stop_flag: Arc<AtomicBool>,
    idr_flag: Arc<AtomicBool>,
    applied_bitrate_kbps: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl DesktopWirelessWorker {
    pub fn start(
        gpu_ctx: Arc<VulkanGpuContext>,
        params: DesktopStreamWorkerParams,
        media_gate: Arc<MediaSessionGate>,
        outbound_tx: mpsc::Sender<MediaOutboundItem>,
        queue_metrics: Option<Arc<SendQueueMetrics>>,
        telemetry_tx: mpsc::Sender<WirelessStreamTelemetryUpdate>,
        provider_factory: Option<DesktopFrameProviderFactory>,
    ) -> Result<Self, String> {
        let capture_source = if params.is_virtual_display {
            DesktopWorkerCaptureSource::WaylandVirtualOutput(params.capture_config.clone())
        } else {
            DesktopWorkerCaptureSource::Auto(params.capture_config.clone())
        };
        Self::start_with_source(
            gpu_ctx,
            params,
            capture_source,
            media_gate,
            outbound_tx,
            queue_metrics,
            telemetry_tx,
            provider_factory,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_source(
        gpu_ctx: Arc<VulkanGpuContext>,
        params: DesktopStreamWorkerParams,
        capture_source: DesktopWorkerCaptureSource,
        media_gate: Arc<MediaSessionGate>,
        outbound_tx: mpsc::Sender<MediaOutboundItem>,
        queue_metrics: Option<Arc<SendQueueMetrics>>,
        telemetry_tx: mpsc::Sender<WirelessStreamTelemetryUpdate>,
        provider_factory: Option<DesktopFrameProviderFactory>,
    ) -> Result<Self, String> {
        let is_hevc = matches!(
            params.codec,
            VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit
        );
        let coded_w = if is_hevc {
            align_hevc_dim_64(params.visible_width)
        } else {
            params.visible_width.max(64) & !1
        };
        let coded_h = if is_hevc {
            align_hevc_dim_64(params.visible_height)
        } else {
            params.visible_height.max(64) & !1
        };

        let mut provider: Box<dyn DesktopFrameProvider> = match provider_factory {
            Some(factory) => factory(&gpu_ctx, params.visible_width, params.visible_height)?,
            None => {
                let src = match capture_source {
                    DesktopWorkerCaptureSource::Auto(cfg) => {
                        DesktopCaptureSource::open_auto(Arc::clone(&gpu_ctx), &cfg)
                    }
                    DesktopWorkerCaptureSource::WaylandVirtualOutput(cfg) => {
                        DesktopCaptureSource::open_wayland_output(Arc::clone(&gpu_ctx), &cfg)
                    }
                    DesktopWorkerCaptureSource::PortalVirtualPipeWire {
                        node_id,
                        pw_fd,
                        cursor_observer,
                    } => DesktopCaptureSource::open_pipewire_node(
                        Arc::clone(&gpu_ctx),
                        pw_fd,
                        node_id,
                        cursor_observer,
                    ),
                }
                .map_err(|err| format!("desktop capture source initialization failed: {err}"))?;
                Box::new(RealDesktopCaptureProvider { source: src })
            }
        };

        let mut enc_cfg = VideoEncoderConfig::new(
            params.codec,
            coded_w,
            coded_h,
            params.fps.max(1),
            u64::from(params.bitrate_kbps.max(500)) * 1_000,
        )
        // 桌面编码对齐官方 PC Full Range（VUI video_full_range_flag = 1 + BT.709 Full Range 矩阵）
        .with_color_range(VideoColorRange::Full);
        // S09 实测桌面 HEVC 无限 GOP（仅起流、切分辨率或收到 0xbd 0x01 时输出 IDR）
        enc_cfg.gop_size = 0;

        let mut encoder = VulkanVideoBackend::new(Arc::clone(&gpu_ctx), enc_cfg)
            .map_err(|err| format!("desktop hardware encoder initialization failed: {err}"))?;
        let mut preprocess = FramePreprocessPass::new(
            Arc::clone(&gpu_ctx),
            coded_w,
            coded_h,
            params.codec.required_input_format(),
        )
        .map_err(|err| format!("desktop GPU preprocess pipeline initialization failed: {err}"))?;
        preprocess.set_color_range(VideoColorRange::Full);

        let (cmd_tx, cmd_rx) = std_mpsc::channel::<DesktopWorkerCommand>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let idr_flag = Arc::new(AtomicBool::new(false));
        let applied_bitrate_kbps = Arc::new(AtomicU32::new(params.bitrate_kbps.max(500)));
        let stop_bg = Arc::clone(&stop_flag);
        let idr_bg = Arc::clone(&idr_flag);
        let applied_bitrate_bg = Arc::clone(&applied_bitrate_kbps);

        let display_id = params.display_id.clone();
        let thread = thread::Builder::new()
            .name(format!("pico-desktop-{}", params.display_id))
            .spawn(move || {
                let mut hmd_ch = params.hmd_video_channel;
                let mut vis_w = params.visible_width.max(64) & !1;
                let mut vis_h = params.visible_height.max(64) & !1;
                let mut cur_coded_w = coded_w;
                let mut cur_coded_h = coded_h;
                let mut cur_fps = params.fps.max(1);
                let mut target_kbps = params.bitrate_kbps;
                let mut active_tracks = params.active_video_tracks.max(1);
                let mut frame_index: u32 = 0;
                let mut total_pushed: u64 = 0;
                let mut rate_window = RateWindow::new();
                let mut last_telemetry_emit = Instant::now() - Duration::from_secs(1);
                let mut last_emitted_fps: f32 = 0.0;
                let mut last_emitted_kbps: u32 = 0;
                let mut awaiting_idr_since: Option<Instant> = None;

                while !stop_bg.load(Ordering::Acquire) {
                    if !media_gate.is_frame_authorized(params.session_gen) {
                        break;
                    }

                    // 处理切分辨率、切帧率、调码率或改通道热控制命令
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            DesktopWorkerCommand::Reconfigure {
                                visible_width,
                                visible_height,
                                fps,
                                bitrate_kbps,
                            } => {
                                let new_vis_w = visible_width.max(64) & !1;
                                let new_vis_h = visible_height.max(64) & !1;
                                let is_hevc = matches!(
                                    params.codec,
                                    VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit
                                );
                                let new_coded_w = if is_hevc {
                                    align_hevc_dim_64(new_vis_w)
                                } else {
                                    new_vis_w
                                };
                                let new_coded_h = if is_hevc {
                                    align_hevc_dim_64(new_vis_h)
                                } else {
                                    new_vis_h
                                };
                                let new_fps = fps.max(1);
                                let resolution_changed = new_vis_w != vis_w
                                    || new_vis_h != vis_h
                                    || new_coded_w != cur_coded_w
                                    || new_coded_h != cur_coded_h;
                                let fps_changed = new_fps != cur_fps;
                                let bitrate_changed = bitrate_kbps != target_kbps;

                                if resolution_changed {
                                    let fmt = params.codec.required_input_format();
                                    if let Err(err) =
                                        preprocess.reconfigure(new_coded_w, new_coded_h, fmt)
                                    {
                                        tracing::warn!(?err, "desktop preprocess hot resize failed");
                                        continue;
                                    }
                                    if let Err(err) =
                                        encoder.reconfigure(new_coded_w, new_coded_h, new_fps)
                                    {
                                        tracing::warn!(?err, "desktop encoder hot resize failed");
                                        continue;
                                    }
                                    vis_w = new_vis_w;
                                    vis_h = new_vis_h;
                                    cur_coded_w = new_coded_w;
                                    cur_coded_h = new_coded_h;
                                    cur_fps = new_fps;
                                    target_kbps = bitrate_kbps.max(500);
                                    let _ = encoder.update_bitrate(u64::from(target_kbps) * 1_000);
                                    applied_bitrate_bg.store(target_kbps, Ordering::Release);
                                    encoder.request_idr();
                                    awaiting_idr_since = Some(Instant::now());
                                    provider.notify_frame_needed(vis_w, vis_h);
                                    // S09 实证：仅当该轨目标可见/编码分辨率实际变化重建编码器时才将 frame_index 归零
                                    frame_index = 0;
                                } else {
                                    if fps_changed {
                                        if let Err(err) =
                                            encoder.reconfigure(cur_coded_w, cur_coded_h, new_fps)
                                        {
                                            tracing::warn!(
                                                ?err,
                                                new_fps,
                                                "desktop encoder hot fps update failed"
                                            );
                                        } else {
                                            cur_fps = new_fps;
                                            // SPS/VUI time_scale 已刷新并请求 IDR，通知帧源平滑补发且绝不归零 frame_index
                                            provider.notify_frame_needed(vis_w, vis_h);
                                        }
                                    }
                                    if bitrate_changed {
                                        target_kbps = bitrate_kbps.max(500);
                                        let _ =
                                            encoder.update_bitrate(u64::from(target_kbps) * 1_000);
                                        applied_bitrate_bg.store(target_kbps, Ordering::Release);
                                    }
                                }
                            }
                            DesktopWorkerCommand::UpdateBitrate(bitrate_kbps) => {
                                let clamped_kbps = bitrate_kbps.max(500);
                                if clamped_kbps != target_kbps {
                                    target_kbps = clamped_kbps;
                                    if let Err(err) =
                                        encoder.update_bitrate(u64::from(clamped_kbps) * 1_000)
                                    {
                                        tracing::warn!(
                                            ?err,
                                            target_kbps = clamped_kbps,
                                            display_id = %display_id,
                                            "desktop encoder online ABR bitrate update failed"
                                        );
                                    } else {
                                        applied_bitrate_bg.store(clamped_kbps, Ordering::Release);
                                        tracing::debug!(
                                            target_kbps = clamped_kbps,
                                            display_id = %display_id,
                                            "applied online ABR bitrate update to desktop video encoder"
                                        );
                                    }
                                }
                            }
                            DesktopWorkerCommand::UpdateOutboundChannel(new_ch) => {
                                hmd_ch = new_ch;
                            }
                            DesktopWorkerCommand::UpdateActiveVideoTracks(tracks) => {
                                active_tracks = tracks.max(1);
                            }
                            DesktopWorkerCommand::SetPaintCursors(paint_cursors) => {
                                provider.set_paint_cursors(paint_cursors);
                            }
                        }
                    }

                    // S09 实证：收到逆向通道 0xbd 0x01 立即触发 IDR，进入 awaiting_idr 丢弃旧 P 帧，且不归零 frame_index
                    if idr_bg.swap(false, Ordering::AcqRel) {
                        encoder.request_idr();
                        awaiting_idr_since = Some(Instant::now());
                        provider.notify_frame_needed(vis_w, vis_h);
                    }

                    let captured = match provider.next_frame(Duration::from_millis(25)) {
                        Ok(Some(f)) => f,
                        Ok(None) => {
                            // 空闲期持续衰减帧率与码率；超过 1 秒无新帧时正确归零 push_fps 并上报。
                            if total_pushed > 0
                                && !stop_bg.load(Ordering::Acquire)
                                && last_telemetry_emit.elapsed() >= Duration::from_millis(250)
                            {
                                let now = Instant::now();
                                let (push_fps, push_bitrate_kbps) = rate_window.snapshot(now);
                                if (push_fps - last_emitted_fps).abs() >= 0.05
                                    || push_bitrate_kbps != last_emitted_kbps
                                {
                                    last_telemetry_emit = now;
                                    last_emitted_fps = push_fps;
                                    last_emitted_kbps = push_bitrate_kbps;
                                    let _ = telemetry_tx.try_send(WirelessStreamTelemetryUpdate {
                                        mode: ActiveStreamingMode::Desktop,
                                        display_id: Some(display_id.clone()),
                                        encoder_backend: "Vulkan Video".to_owned(),
                                        codec_name: codec_profile_display_name(params.codec)
                                            .to_owned(),
                                        visible_width: vis_w,
                                        visible_height: vis_h,
                                        coded_width: cur_coded_w,
                                        coded_height: cur_coded_h,
                                        active_video_tracks: active_tracks,
                                        push_fps,
                                        push_bitrate_kbps,
                                        target_bitrate_kbps: target_kbps,
                                        pushed_frame_count: total_pushed,
                                    });
                                }
                            }
                            continue;
                        }
                        Err(err) => {
                            tracing::warn!(%err, "desktop capture source read error; stopping stream worker");
                            break;
                        }
                    };

                    if stop_bg.load(Ordering::Acquire)
                        || !media_gate.is_frame_authorized(params.session_gen)
                    {
                        break;
                    }

                    let capture_ts_ns = captured.timestamp_ns.as_ns().max(0) as u64;
                    let encode_start = Instant::now();
                    let copy_target = encoder.prepare_input_target();
                    let mut _uploaded_keepalive = None;

                    // GPU 信号量直连 Compute 预处理与 Vulkan Video 硬件编码（消除中间 CPU vkWaitForFences）
                    let pending_res = match &captured.backing {
                        CapturedFrameBacking::PooledDmaBuf {
                            image,
                            image_view,
                            vk_format,
                            swap_rb,
                            flip_y,
                            ..
                        } => {
                            let input = PreprocessInputSource::Single {
                                source: PreprocessTextureViewDesc {
                                    image: *image,
                                    cached_view: *image_view,
                                    format: *vk_format,
                                    array_layer: 0,
                                    src_rect: PreprocessSourceRect::FULL,
                                    current_layout: vk::ImageLayout::GENERAL,
                                },
                                swap_rb: *swap_rb,
                                flip_y: *flip_y,
                            };
                            preprocess.submit_frame_async(
                                &input,
                                Some((vis_w, vis_h)),
                                None,
                                Some(copy_target),
                            )
                        }
                        CapturedFrameBacking::ImportedDmaBuf {
                            imported,
                            swap_rb,
                            flip_y,
                        } => {
                            let input = PreprocessInputSource::Single {
                                source: PreprocessTextureViewDesc {
                                    image: imported.image,
                                    cached_view: Some(imported.view),
                                    format: imported.vk_format,
                                    array_layer: 0,
                                    src_rect: PreprocessSourceRect::FULL,
                                    current_layout: vk::ImageLayout::GENERAL,
                                },
                                swap_rb: *swap_rb,
                                flip_y: *flip_y,
                            };
                            preprocess.submit_frame_async(
                                &input,
                                Some((vis_w, vis_h)),
                                None,
                                Some(copy_target),
                            )
                        }
                        CapturedFrameBacking::CpuPixels {
                            pixels,
                            stride_bytes,
                            vk_format,
                            swap_rb,
                            flip_y,
                        } => match preprocess.upload_cpu_pixels(
                            pixels,
                            captured.width,
                            captured.height,
                            *stride_bytes,
                            *vk_format,
                        ) {
                            Ok(uploaded) => {
                                let input = PreprocessInputSource::Single {
                                    source: PreprocessTextureViewDesc {
                                        image: uploaded.image,
                                        cached_view: Some(uploaded.view),
                                        format: uploaded.format,
                                        array_layer: 0,
                                        src_rect: PreprocessSourceRect::FULL,
                                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                    },
                                    swap_rb: *swap_rb,
                                    flip_y: *flip_y,
                                };
                                let res = preprocess.submit_frame_async(
                                    &input,
                                    Some((vis_w, vis_h)),
                                    None,
                                    Some(copy_target),
                                );
                                _uploaded_keepalive = Some(uploaded);
                                res
                            }
                            Err(err) => Err(err),
                        },
                    };

                    let mut pending = match pending_res {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(?err, "desktop frame GPU preprocess submit failed");
                            continue;
                        }
                    };

                    let pkt_res = encoder.encode_prepared_frame(capture_ts_ns as i64);
                    if pkt_res.is_ok() {
                        pending.mark_gpu_completed();
                    }
                    // encode_fence 完成后立刻释放预处理暂存与采集帧租约，归还 DMA-BUF 槽位给独立采集线程
                    drop(pending);
                    drop(_uploaded_keepalive);
                    drop(captured);

                    let pkt = match pkt_res {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(?err, "desktop frame hardware encode failed");
                            continue;
                        }
                    };
                    if idr_bg.swap(false, Ordering::AcqRel) {
                        encoder.request_idr();
                        awaiting_idr_since = Some(Instant::now());
                        if let Some(m) = queue_metrics.as_deref() {
                            m.mark_channel_awaiting_idr(hmd_ch);
                        }
                    }
                    let was_awaiting_idr = awaiting_idr_since.is_some();
                    if should_drop_non_keyframe_while_awaiting_idr(
                        &mut awaiting_idr_since,
                        pkt.is_keyframe,
                        Instant::now(),
                    ) {
                        encoder.request_idr();
                        provider.notify_frame_needed(vis_w, vis_h);
                        continue;
                    }
                    if was_awaiting_idr
                        && awaiting_idr_since.is_none()
                        && !pkt.is_keyframe
                        && let Some(m) = queue_metrics.as_deref()
                    {
                        // 极端安全窗超时放行非关键帧时同步清除写队列 awaiting_idr，防止永久丢包死锁
                        m.clear_channel_awaiting_idr(hmd_ch);
                    }
                    let encode_ms =
                        encode_start.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                    let send_ts_ms = (MonotonicNs::now_non_negative_us() / 1_000) as u32;

                    let header = VideoFrameHeader::desktop(
                        frame_index,
                        capture_ts_ns,
                        send_ts_ms,
                        encode_ms,
                    );
                    let Some(mux_bytes) = encode_desktop_mux_or_request_idr(
                        hmd_ch,
                        &header,
                        &pkt.annex_b_data,
                        &mut encoder,
                    ) else {
                        continue;
                    };
                    let payload_bytes = mux_bytes.len();
                    match send_media_item_interruptible(
                        &outbound_tx,
                        queue_metrics.as_deref(),
                        MediaOutboundItem::VideoSingle {
                            channel: hmd_ch,
                            is_keyframe: pkt.is_keyframe,
                            frame: mux_bytes,
                        },
                        &stop_bg,
                        &media_gate,
                        params.session_gen,
                    ) {
                        MuxSendOutcome::Sent => {}
                        MuxSendOutcome::DroppedCongested => {
                            tracing::warn!(
                                frame_index,
                                "desktop outbound channel congested; dropped encoded frame and requested IDR"
                            );
                            encoder.request_idr();
                            awaiting_idr_since = Some(Instant::now());
                            if let Some(m) = queue_metrics.as_deref() {
                                m.mark_channel_awaiting_idr(hmd_ch);
                            }
                            continue;
                        }
                        MuxSendOutcome::Disconnected => break,
                    }

                    frame_index = frame_index.wrapping_add(1);
                    total_pushed = total_pushed.saturating_add(1);
                    let now = Instant::now();
                    rate_window.record(now, payload_bytes);

                    if !stop_bg.load(Ordering::Acquire)
                        && (total_pushed == 1
                            || last_telemetry_emit.elapsed() >= Duration::from_millis(250))
                    {
                        last_telemetry_emit = now;
                        let (push_fps, push_bitrate_kbps) = rate_window.snapshot(now);
                        last_emitted_fps = push_fps;
                        last_emitted_kbps = push_bitrate_kbps;
                        let _ = telemetry_tx.try_send(WirelessStreamTelemetryUpdate {
                            mode: ActiveStreamingMode::Desktop,
                            display_id: Some(display_id.clone()),
                            encoder_backend: "Vulkan Video".to_owned(),
                            codec_name: codec_profile_display_name(params.codec).to_owned(),
                            visible_width: vis_w,
                            visible_height: vis_h,
                            coded_width: cur_coded_w,
                            coded_height: cur_coded_h,
                            active_video_tracks: active_tracks,
                            push_fps,
                            push_bitrate_kbps,
                            target_bitrate_kbps: target_kbps,
                            pushed_frame_count: total_pushed,
                        });
                    }
                }
            })
            .map_err(|err| format!("failed to spawn desktop streaming thread: {err}"))?;

        Ok(Self {
            cmd_tx,
            stop_flag,
            idr_flag,
            applied_bitrate_kbps,
            thread: Some(thread),
        })
    }

    pub fn applied_bitrate_kbps(&self) -> u32 {
        self.applied_bitrate_kbps.load(Ordering::Acquire)
    }

    pub fn reconfigure(
        &self,
        visible_width: u32,
        visible_height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) {
        let _ = self.cmd_tx.send(DesktopWorkerCommand::Reconfigure {
            visible_width,
            visible_height,
            fps,
            bitrate_kbps,
        });
    }

    pub fn update_bitrate(&self, bitrate_kbps: u32) {
        let _ = self
            .cmd_tx
            .send(DesktopWorkerCommand::UpdateBitrate(bitrate_kbps));
    }

    pub fn update_outbound_channel(&self, hmd_video_channel: u8) {
        let _ = self
            .cmd_tx
            .send(DesktopWorkerCommand::UpdateOutboundChannel(
                hmd_video_channel,
            ));
    }

    pub fn update_active_video_tracks(&self, active_video_tracks: u32) {
        let _ = self
            .cmd_tx
            .send(DesktopWorkerCommand::UpdateActiveVideoTracks(
                active_video_tracks,
            ));
    }

    /// 热切换桌面视频主采集的内嵌光标开关（进入 `PCHActive` 态 B 关、退出恢复开）。
    pub fn set_paint_cursors(&self, paint_cursors: bool) {
        let _ = self
            .cmd_tx
            .send(DesktopWorkerCommand::SetPaintCursors(paint_cursors));
    }

    /// 收到逆向通道 `0xbd 0x01` 时调用：立即触发编码器输出 IDR 且不归零 `frame_index`。
    pub fn request_idr(&self) {
        self.idr_flag.store(true, Ordering::Release);
    }

    /// 通知工作线程退出并取出 `JoinHandle` 交由调用方在阻塞池异步回收，绝不阻塞 Tokio 主事件循环。
    pub fn stop_nonblocking(mut self) -> Option<JoinHandle<()>> {
        self.stop_flag.store(true, Ordering::Release);
        self.thread.take()
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DesktopWirelessWorker {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

// =============================================================================
// VR 双目独立通道无线出画工作线程（左眼 Ch 0x05 + 右眼 Ch 0x07 + 60B VR 头）
// =============================================================================

#[derive(Clone, Copy, Debug)]
pub struct VrStereoWorkerParams {
    pub session_gen: u64,
    pub left_hmd_channel: u8,
    pub right_hmd_channel: u8,
    pub encode_config: VrStereoEncodeConfig,
    pub resolved_codec: VideoCodecProfile,
}

const VR_WORKER_FRAME_QUEUE_CAP: usize = 4;

struct VrFrameQueueState {
    frames: VecDeque<SubmittedOpenXrFrame>,
    sender_closed: bool,
    receiver_closed: bool,
}

struct VrFrameQueue {
    state: Mutex<VrFrameQueueState>,
    cvar: Condvar,
}

impl VrFrameQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(VrFrameQueueState {
                frames: VecDeque::with_capacity(VR_WORKER_FRAME_QUEUE_CAP),
                sender_closed: false,
                receiver_closed: false,
            }),
            cvar: Condvar::new(),
        }
    }

    #[allow(clippy::result_large_err)]
    fn try_push(&self, frame: SubmittedOpenXrFrame) -> Result<(), SubmittedOpenXrFrame> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.sender_closed
            || guard.receiver_closed
            || guard.frames.len() >= VR_WORKER_FRAME_QUEUE_CAP
        {
            return Err(frame);
        }
        guard.frames.push_back(frame);
        drop(guard);
        self.cvar.notify_one();
        Ok(())
    }

    fn close_sender(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.sender_closed {
            guard.sender_closed = true;
            drop(guard);
            self.cvar.notify_all();
        }
    }

    fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<SubmittedOpenXrFrame, std_mpsc::RecvTimeoutError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(frame) = guard.frames.pop_front() {
            return Ok(frame);
        }
        if guard.sender_closed || guard.receiver_closed {
            return Err(std_mpsc::RecvTimeoutError::Disconnected);
        }
        let (mut guard, _) = self
            .cvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        if let Some(frame) = guard.frames.pop_front() {
            return Ok(frame);
        }
        if guard.sender_closed || guard.receiver_closed {
            return Err(std_mpsc::RecvTimeoutError::Disconnected);
        }
        Err(std_mpsc::RecvTimeoutError::Timeout)
    }

    fn close_receiver_and_drain(&self) -> Vec<SubmittedOpenXrFrame> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.receiver_closed = true;
        guard.frames.drain(..).collect()
    }
}

fn emit_completed_openxr_consume(
    complete_tx: &mpsc::Sender<CompletedOpenXrConsume>,
    session_id: u64,
    in_flight_slots: Vec<(u64, u32)>,
) {
    if in_flight_slots.is_empty() {
        return;
    }
    let mut pending = CompletedOpenXrConsume {
        session_id,
        in_flight_slots,
    };
    for _ in 0..50 {
        match complete_tx.try_send(pending) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => return,
            Err(mpsc::error::TrySendError::Full(msg)) => {
                pending = msg;
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
    tracing::warn!(
        session_id,
        "vr_complete_tx remained full for 50ms while returning OpenXR swapchain slots"
    );
}

pub struct VrStereoWirelessWorker {
    frame_queue: Arc<VrFrameQueue>,
    exit_frames_tx: Option<std_mpsc::SyncSender<Vec<Bytes>>>,
    stop_flag: Arc<AtomicBool>,
    left_idr_flag: Arc<AtomicBool>,
    right_idr_flag: Arc<AtomicBool>,
    target_total_bitrate_kbps: Arc<AtomicU32>,
    draining_detached: bool,
    thread: Option<JoinHandle<()>>,
}

impl VrStereoWirelessWorker {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        gpu_ctx: Arc<VulkanGpuContext>,
        params: VrStereoWorkerParams,
        media_gate: Arc<MediaSessionGate>,
        outbound_tx: mpsc::Sender<MediaOutboundItem>,
        queue_metrics: Option<Arc<SendQueueMetrics>>,
        vr_pose_rx: watch::Receiver<VrRenderPoseSnapshot>,
        complete_tx: mpsc::Sender<CompletedOpenXrConsume>,
        telemetry_tx: mpsc::Sender<WirelessStreamTelemetryUpdate>,
    ) -> Result<Self, String> {
        let (effective_w, effective_h) = params.encode_config.effective_eye_extent();
        let (coded_w, coded_h) = params.encode_config.coded_eye_extent();
        let visible_extent = Some((effective_w, effective_h));
        let initial_total_kbps = params
            .encode_config
            .per_eye_bitrate_kbps()
            .saturating_mul(2);
        let per_eye_bps = u64::from(params.encode_config.per_eye_bitrate_kbps().max(500)) * 1_000;
        let fps = params.encode_config.refresh_rate.max(1);
        let fmt: PreprocessOutputFormat = params.resolved_codec.required_input_format();

        // 官方双端 VR 全链路统一采用 BT.709 Full Range（色彩空间与码流 VUI full_range=1 对齐）。
        let mut enc_cfg =
            VideoEncoderConfig::new(params.resolved_codec, coded_w, coded_h, fps, per_eye_bps)
                .with_color_range(VideoColorRange::Full);
        // S10 实测 VR 双目无限 GOP（仅首帧与收到对应眼 0xbd 0x01 时输出 IDR）
        enc_cfg.gop_size = 0;

        let mut left_encoder = VulkanVideoBackend::new(Arc::clone(&gpu_ctx), enc_cfg)
            .map_err(|err| format!("VR left-eye hardware encoder initialization failed: {err}"))?;
        let mut right_encoder = VulkanVideoBackend::new(Arc::clone(&gpu_ctx), enc_cfg)
            .map_err(|err| format!("VR right-eye hardware encoder initialization failed: {err}"))?;
        let mut left_preprocess =
            FramePreprocessPass::new(Arc::clone(&gpu_ctx), coded_w, coded_h, fmt).map_err(
                |err| format!("VR left-eye preprocess pipeline initialization failed: {err}"),
            )?;
        left_preprocess.set_color_range(VideoColorRange::Full);
        let mut right_preprocess =
            FramePreprocessPass::new(Arc::clone(&gpu_ctx), coded_w, coded_h, fmt).map_err(
                |err| format!("VR right-eye preprocess pipeline initialization failed: {err}"),
            )?;
        right_preprocess.set_color_range(VideoColorRange::Full);

        let frame_queue = Arc::new(VrFrameQueue::new());
        let (exit_frames_tx, exit_frames_rx) = std_mpsc::sync_channel::<Vec<Bytes>>(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let left_idr_flag = Arc::new(AtomicBool::new(false));
        let right_idr_flag = Arc::new(AtomicBool::new(false));
        let target_total_bitrate_kbps = Arc::new(AtomicU32::new(initial_total_kbps));

        let frame_queue_bg = Arc::clone(&frame_queue);
        let stop_bg = Arc::clone(&stop_flag);
        let left_idr_bg = Arc::clone(&left_idr_flag);
        let right_idr_bg = Arc::clone(&right_idr_flag);
        let target_total_bg = Arc::clone(&target_total_bitrate_kbps);

        let thread = thread::Builder::new()
            .name("pico-vr-stereo-stream".to_owned())
            .spawn(move || {
                let worker_started_at = Instant::now();
                let mut idle_placeholder_pushed = false;
                let mut last_idle_placeholder_at: Option<Instant> = None;
                let mut idle_black_tex: Option<UploadedCpuImage> = None;
                let mut current_total_kbps = initial_total_kbps;
                let mut frame_index: u32 = 0;
                let mut total_pushed: u64 = 0;
                let mut last_valid_pose_snap = *vr_pose_rx.borrow();
                let mut rate_window = RateWindow::new();
                let mut last_telemetry_emit = Instant::now() - Duration::from_secs(1);
                let mut last_emitted_fps: f32 = 0.0;
                let mut last_emitted_kbps: u32 = 0;
                let mut left_awaiting_idr_since: Option<Instant> = None;
                let mut right_awaiting_idr_since: Option<Instant> = None;

                while !stop_bg.load(Ordering::Acquire) {
                    if !media_gate.is_frame_authorized(params.session_gen) {
                        break;
                    }

                    // 在线动态码率更新：每帧开始前检查目标总码率并平滑均分至左右眼编码器（不重建会话、不闪烁）。
                    let desired_total_kbps = target_total_bg.load(Ordering::Acquire).max(1_000);
                    if desired_total_kbps != current_total_kbps {
                        let per_eye_kbps = (desired_total_kbps / 2).max(500);
                        let per_eye_bps = u64::from(per_eye_kbps) * 1_000;
                        let left_res = left_encoder.update_bitrate(per_eye_bps);
                        let right_res = right_encoder.update_bitrate(per_eye_bps);
                        if let Err(err) = left_res {
                            tracing::warn!(
                                ?err,
                                per_eye_kbps,
                                "VR left-eye online ABR bitrate update failed"
                            );
                        }
                        if let Err(err) = right_res {
                            tracing::warn!(
                                ?err,
                                per_eye_kbps,
                                "VR right-eye online ABR bitrate update failed"
                            );
                        }
                        current_total_kbps = desired_total_kbps;
                        tracing::debug!(
                            total_kbps = current_total_kbps,
                            per_eye_kbps,
                            "applied online ABR bitrate update to VR stereo encoders"
                        );
                    }

                    let mut submitted = match frame_queue_bg.recv_timeout(Duration::from_millis(25))
                    {
                        Ok(f) => f,
                        Err(std_mpsc::RecvTimeoutError::Timeout) => {
                            // OpenXR 应用加载期间（尚未递交任何真实渲染帧）：
                            // 在 350ms 空载或收到头显按需 IDR 请求时推送纯黑双目占位 IDR 帧，
                            // 确保头显 MediaCodec 立即完成首帧解码初始化而不是一直黑死在 0 帧等待；
                            // 并在推送后重武装双目 IDR，保证第一帧真实游戏画面到达时立即以 IDR 切入。
                            let pending_idle_idr = left_idr_bg.load(Ordering::Acquire)
                                || right_idr_bg.load(Ordering::Acquire);
                            let should_emit_idle_placeholder = total_pushed == 0
                                && !stop_bg.load(Ordering::Acquire)
                                && media_gate.is_frame_authorized(params.session_gen)
                                && ((!idle_placeholder_pushed
                                    && worker_started_at.elapsed() >= Duration::from_millis(350))
                                    || (pending_idle_idr
                                        && last_idle_placeholder_at
                                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(250))));
                            if should_emit_idle_placeholder {
                                left_idr_bg.store(false, Ordering::Release);
                                right_idr_bg.store(false, Ordering::Release);
                                if idle_black_tex.is_none() {
                                    let black_rgba = [0u8, 0, 0, 255].repeat(64 * 64);
                                    idle_black_tex = left_preprocess
                                        .upload_cpu_pixels(
                                            &black_rgba,
                                            64,
                                            64,
                                            64 * 4,
                                            vk::Format::R8G8B8A8_UNORM,
                                        )
                                        .ok();
                                }
                                if let Some(ref black) = idle_black_tex {
                                    left_encoder.request_idr();
                                    right_encoder.request_idr();
                                    let black_input = PreprocessInputSource::Single {
                                        source: PreprocessTextureViewDesc {
                                            image: black.image,
                                            cached_view: Some(black.view),
                                            format: vk::Format::R8G8B8A8_UNORM,
                                            array_layer: 0,
                                            src_rect: PreprocessSourceRect::FULL,
                                            current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                        },
                                        swap_rb: false,
                                        flip_y: false,
                                    };
                                    let l_target = left_encoder.prepare_input_target();
                                    let r_target = right_encoder.prepare_input_target();
                                    let now_ns = MonotonicNs::now().as_ns();
                                    if let Ok(mut lp) = left_preprocess.submit_frame_with_warp_async(
                                        &black_input,
                                        visible_extent,
                                        PreprocessWarpConfig::Linear,
                                        None,
                                        Some(l_target),
                                    ) && let Ok(ltok) = left_encoder.submit_prepared_frame(now_ns)
                                    {
                                        if let Ok(mut rp) = right_preprocess
                                            .submit_frame_with_warp_async(
                                                &black_input,
                                                visible_extent,
                                                PreprocessWarpConfig::Linear,
                                                None,
                                                Some(r_target),
                                            )
                                            && let Ok(rtok) =
                                                right_encoder.submit_prepared_frame(now_ns)
                                        {
                                            let l_res = left_encoder.finish_submitted_frame(ltok);
                                            if l_res.is_ok() {
                                                lp.mark_gpu_completed();
                                            }
                                            drop(lp);
                                            let r_res = right_encoder.finish_submitted_frame(rtok);
                                            if r_res.is_ok() {
                                                rp.mark_gpu_completed();
                                            }
                                            drop(rp);
                                            if let (Ok(lpkt), Ok(rpkt)) = (l_res, r_res) {
                                                let latest_pose = *vr_pose_rx.borrow();
                                                if latest_pose.valid {
                                                    last_valid_pose_snap = latest_pose;
                                                }
                                                let p = if latest_pose.valid {
                                                    latest_pose
                                                } else {
                                                    last_valid_pose_snap
                                                };
                                                let q = if p.valid {
                                                    p.hmd_quat_xyzw
                                                } else {
                                                    [0.0, 0.0, 0.0, 1.0]
                                                };
                                                let pos = if p.valid {
                                                    p.hmd_pos_xyz
                                                } else {
                                                    [0.0, 0.0, 0.0]
                                                };
                                                let l_hdr = VideoFrameHeader::vr_from_hmd_pose(
                                                    frame_index,
                                                    q,
                                                    pos,
                                                    [0.5, 0.5],
                                                    p.hmd_timestamp_ns,
                                                    0,
                                                    0,
                                                    0,
                                                );
                                                let r_hdr = VideoFrameHeader::vr_from_hmd_pose(
                                                    frame_index,
                                                    q,
                                                    pos,
                                                    [0.5, 0.5],
                                                    p.hmd_timestamp_ns,
                                                    0,
                                                    0,
                                                    0,
                                                );
                                                if let (Ok(lmux), Ok(rmux)) = (
                                                    encode_video_mux_frame(
                                                        params.left_hmd_channel,
                                                        &l_hdr,
                                                        &lpkt.annex_b_data,
                                                    ),
                                                    encode_video_mux_frame(
                                                        params.right_hmd_channel,
                                                        &r_hdr,
                                                        &rpkt.annex_b_data,
                                                    ),
                                                ) && matches!(
                                                    send_media_item_interruptible(
                                                        &outbound_tx,
                                                        queue_metrics.as_deref(),
                                                        MediaOutboundItem::StereoPair {
                                                            left_channel: params.left_hmd_channel,
                                                            right_channel: params.right_hmd_channel,
                                                            is_keyframe: lpkt.is_keyframe
                                                                && rpkt.is_keyframe,
                                                            left: lmux,
                                                            right: rmux,
                                                        },
                                                        &stop_bg,
                                                        &media_gate,
                                                        params.session_gen,
                                                    ),
                                                    MuxSendOutcome::Sent
                                                ) {
                                                    frame_index = frame_index.wrapping_add(1);
                                                    idle_placeholder_pushed = true;
                                                    last_idle_placeholder_at = Some(Instant::now());
                                                }
                                            }
                                        } else {
                                            if left_encoder.finish_submitted_frame(ltok).is_ok() {
                                                lp.mark_gpu_completed();
                                            }
                                            drop(lp);
                                        }
                                    }
                                    left_encoder.request_idr();
                                    right_encoder.request_idr();
                                }
                            }
                            if total_pushed > 0
                                && !stop_bg.load(Ordering::Acquire)
                                && last_telemetry_emit.elapsed() >= Duration::from_millis(250)
                            {
                                let now = Instant::now();
                                let (push_fps, push_bitrate_kbps) = rate_window.snapshot(now);
                                if (push_fps - last_emitted_fps).abs() >= 0.05
                                    || push_bitrate_kbps != last_emitted_kbps
                                {
                                    last_telemetry_emit = now;
                                    last_emitted_fps = push_fps;
                                    last_emitted_kbps = push_bitrate_kbps;
                                    let _ = telemetry_tx.try_send(WirelessStreamTelemetryUpdate {
                                        mode: ActiveStreamingMode::VrStereo,
                                        display_id: None,
                                        encoder_backend: "Vulkan Video".to_owned(),
                                        codec_name: codec_profile_display_name(
                                            params.resolved_codec,
                                        )
                                        .to_owned(),
                                        visible_width: params.encode_config.src_eye_width,
                                        visible_height: params.encode_config.src_eye_height,
                                        coded_width: coded_w,
                                        coded_height: coded_h,
                                        active_video_tracks: 2,
                                        push_fps,
                                        push_bitrate_kbps,
                                        target_bitrate_kbps: current_total_kbps,
                                        pushed_frame_count: total_pushed,
                                    });
                                }
                            }
                            continue;
                        }
                        Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                    };

                    if stop_bg.load(Ordering::Acquire)
                        || !media_gate.is_frame_authorized(params.session_gen)
                    {
                        emit_completed_openxr_consume(
                            &complete_tx,
                            submitted.session_id,
                            submitted.in_flight_slots,
                        );
                        break;
                    }

                    let render_start = Instant::now();
                    let Some(layer) = submitted.layers.first() else {
                        emit_completed_openxr_consume(
                            &complete_tx,
                            submitted.session_id,
                            submitted.in_flight_slots,
                        );
                        continue;
                    };
                    if layer.views.len() < 2 {
                        emit_completed_openxr_consume(
                            &complete_tx,
                            submitted.session_id,
                            submitted.in_flight_slots,
                        );
                        continue;
                    }

                    let left_view = &layer.views[0];
                    let right_view = &layer.views[1];
                    let left_desc = resolve_eye_texture_desc(&submitted, left_view);
                    let right_desc = resolve_eye_texture_desc(&submitted, right_view);

                    let (Some((left_tex, left_tex_extent)), Some((mut right_tex, right_tex_extent))) =
                        (left_desc, right_desc)
                    else {
                        tracing::debug!(
                            session_id = submitted.session_id,
                            "OpenXR submitted frame carries no real Vulkan swapchain image; skipping encode and releasing slot"
                        );
                        emit_completed_openxr_consume(
                            &complete_tx,
                            submitted.session_id,
                            submitted.in_flight_slots,
                        );
                        continue;
                    };

                    // 左右眼若共享同一张 Swapchain 图像的同一 array_layer（如单图 SBS），
                    // 左眼预处理先将其切到 SHADER_READ_ONLY_OPTIMAL，右眼沿用该布局避免重复无效转换。
                    if right_tex.image == left_tex.image
                        && right_tex.array_layer == left_tex.array_layer
                    {
                        right_tex.current_layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
                    }

                    let left_input = PreprocessInputSource::Single {
                        source: left_tex,
                        swap_rb: false,
                        flip_y: false,
                    };
                    let right_input = PreprocessInputSource::Single {
                        source: right_tex,
                        swap_rb: false,
                        flip_y: false,
                    };

                    if left_idr_bg.swap(false, Ordering::AcqRel) {
                        left_encoder.request_idr();
                        left_awaiting_idr_since = Some(Instant::now());
                    }
                    if right_idr_bg.swap(false, Ordering::AcqRel) {
                        right_encoder.request_idr();
                        right_awaiting_idr_since = Some(Instant::now());
                    }

                    let left_sync_fd = submitted.sync_fd.take();
                    let right_sync_fd = match duplicate_right_eye_sync_fd(left_sync_fd.as_ref()) {
                        Ok(fd) => fd,
                        Err(()) => {
                            tracing::warn!(
                                session_id = submitted.session_id,
                                "failed to duplicate OpenXR acquire sync_fd for right eye; skipping stereo frame and releasing slot"
                            );
                            emit_completed_openxr_consume(
                                &complete_tx,
                                submitted.session_id,
                                submitted.in_flight_slots,
                            );
                            continue;
                        }
                    };

                    let left_target = left_encoder.prepare_input_target();
                    let right_target = right_encoder.prepare_input_target();
                    let display_time_ns = submitted.display_time.as_ns();

                    // 在送入 GPU 预处理与编码前冻结本帧注视点坐标及渲染位姿/时间戳配对：
                    // 保证正向 ET-AADT 着色器使用的注视中心与发往头显 60B 包头 [32..40] 严格同帧一致，
                    // 且 [4..32] 渲染位姿与 [40..48] hmd_timestamp_ns 不被 10ms 编码耗时后的新网络包覆盖。
                    let latest_pose = *vr_pose_rx.borrow();
                    if latest_pose.valid {
                        last_valid_pose_snap = latest_pose;
                    }
                    let pose_snap = if latest_pose.valid {
                        latest_pose
                    } else {
                        last_valid_pose_snap
                    };
                    // 在送入 GPU 预处理与编码前执行唯一一次按单眼渲染分辨率的 ET-AADT 色度网格对齐并冻结本帧配对：
                    // 保证正向 ET-AADT 着色器使用的注视中心与发往头显 60B 包头 [32..40] 严格同帧一致。
                    let frozen_left_uv = sanitize_header_foveation_uv(
                        pose_snap.left_foveation_uv,
                        params.encode_config.src_eye_width,
                        params.encode_config.src_eye_height,
                    );
                    let frozen_right_uv = sanitize_header_foveation_uv(
                        pose_snap.right_foveation_uv,
                        params.encode_config.src_eye_width,
                        params.encode_config.src_eye_height,
                    );
                    let (left_warp, right_warp) = match params.encode_config.scaling_mode {
                        VrEncodeScalingMode::EtAadt => {
                            let large_size = VrEncodeScalingMode::is_et_aadt_large_tier(
                                params.encode_config.src_eye_width,
                            );
                            (
                                PreprocessWarpConfig::EtAadt {
                                    center_uv: frozen_left_uv,
                                    large_size,
                                    src_extent: Some(left_tex_extent),
                                },
                                PreprocessWarpConfig::EtAadt {
                                    center_uv: frozen_right_uv,
                                    large_size,
                                    src_extent: Some(right_tex_extent),
                                },
                            )
                        }
                        VrEncodeScalingMode::LinearDirect
                        | VrEncodeScalingMode::ScaledHalfLinear => (
                            PreprocessWarpConfig::Linear,
                            PreprocessWarpConfig::Linear,
                        ),
                    };
                    let (render_quat, render_pos, hmd_pose_ts_ns, pose_origin_host_ns) =
                        resolve_vr_render_pose_and_timestamps(
                            layer.render_head_pose.as_ref(),
                            left_view,
                            right_view,
                            &pose_snap,
                            display_time_ns,
                        );

                    // 双目流水提交：左眼预处理 -> 左眼编码提交 -> 右眼预处理 -> 右眼编码提交（零中间 CPU Fence 串行等待）
                    let mut left_pending = match left_preprocess.submit_frame_with_warp_async(
                        &left_input,
                        visible_extent,
                        left_warp,
                        left_sync_fd,
                        Some(left_target),
                    ) {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(?err, "VR left-eye GPU preprocess submit failed");
                            emit_completed_openxr_consume(
                                &complete_tx,
                                submitted.session_id,
                                submitted.in_flight_slots,
                            );
                            continue;
                        }
                    };

                    let left_enc_start = Instant::now();
                    let left_in_flight = match left_encoder.submit_prepared_frame(display_time_ns) {
                        Ok(token) => token,
                        Err(err) => {
                            tracing::warn!(?err, "VR left-eye hardware encode submit failed");
                            drop(left_pending);
                            emit_completed_openxr_consume(
                                &complete_tx,
                                submitted.session_id,
                                submitted.in_flight_slots,
                            );
                            continue;
                        }
                    };

                    let mut right_pending = match right_preprocess.submit_frame_with_warp_async(
                        &right_input,
                        visible_extent,
                        right_warp,
                        right_sync_fd,
                        Some(right_target),
                    ) {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(?err, "VR right-eye GPU preprocess submit failed");
                            // 回收已在途的左眼编码任务后再归还槽位，保证 Vulkan 命令缓冲与 Fence 状态完整；
                            // 该对帧被丢弃未发往头显，必须请求左眼下一帧输出 IDR 以防无限 GOP 参考链断裂。
                            if left_encoder.finish_submitted_frame(left_in_flight).is_ok() {
                                left_pending.mark_gpu_completed();
                            }
                            mark_vr_dropped_after_left_finish(&mut left_encoder);
                            drop(left_pending);
                            emit_completed_openxr_consume(
                                &complete_tx,
                                submitted.session_id,
                                submitted.in_flight_slots,
                            );
                            continue;
                        }
                    };

                    let right_enc_start = Instant::now();
                    let right_in_flight = match right_encoder.submit_prepared_frame(display_time_ns)
                    {
                        Ok(token) => token,
                        Err(err) => {
                            tracing::warn!(?err, "VR right-eye hardware encode submit failed");
                            if left_encoder.finish_submitted_frame(left_in_flight).is_ok() {
                                left_pending.mark_gpu_completed();
                            }
                            mark_vr_dropped_after_left_finish(&mut left_encoder);
                            drop(left_pending);
                            drop(right_pending);
                            emit_completed_openxr_consume(
                                &complete_tx,
                                submitted.session_id,
                                submitted.in_flight_slots,
                            );
                            continue;
                        }
                    };

                    let render_duration_ms = if frame_index == 0 {
                        0
                    } else {
                        render_start.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
                    };

                    // 依次等待回收左眼与右眼码流、立即归还 OpenXR Swapchain 槽位，
                    // 确认双目均编码与封装成功后再成对发出左右眼通道包
                    let left_pkt_res = left_encoder.finish_submitted_frame(left_in_flight);
                    if left_pkt_res.is_ok() {
                        left_pending.mark_gpu_completed();
                    }
                    drop(left_pending);
                    let left_enc_ms = left_enc_start
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u32::MAX)) as u32;

                    let right_pkt_res = right_encoder.finish_submitted_frame(right_in_flight);
                    if right_pkt_res.is_ok() {
                        right_pending.mark_gpu_completed();
                    }
                    drop(right_pending);
                    let right_enc_ms = right_enc_start
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u32::MAX)) as u32;

                    let pose_age_ms = if pose_origin_host_ns > 0 {
                        (MonotonicNs::now()
                            .as_ns()
                            .saturating_sub(pose_origin_host_ns)
                            .max(0)
                            / 1_000_000)
                            .min(i64::from(u32::MAX)) as u32
                    } else {
                        0
                    };

                    // 双目 GPU 预处理与编码均已读完 Swapchain 图像，立即归还 OpenXR Swapchain 槽位至 Free/AcquiredByApp
                    emit_completed_openxr_consume(
                        &complete_tx,
                        submitted.session_id,
                        submitted.in_flight_slots.clone(),
                    );
                    drop(submitted);

                    let Some((left_pkt, right_pkt)) = unwrap_vr_encoded_pair_or_request_idr(
                        left_pkt_res,
                        right_pkt_res,
                        &mut left_encoder,
                        &mut right_encoder,
                    ) else {
                        let now_drop = Instant::now();
                        left_awaiting_idr_since = Some(now_drop);
                        right_awaiting_idr_since = Some(now_drop);
                        continue;
                    };

                    if left_idr_bg.swap(false, Ordering::AcqRel) {
                        left_encoder.request_idr();
                        left_awaiting_idr_since = Some(Instant::now());
                        if let Some(m) = queue_metrics.as_deref() {
                            m.mark_channel_awaiting_idr(params.left_hmd_channel);
                            m.mark_channel_awaiting_idr(params.right_hmd_channel);
                        }
                    }
                    if right_idr_bg.swap(false, Ordering::AcqRel) {
                        right_encoder.request_idr();
                        right_awaiting_idr_since = Some(Instant::now());
                        if let Some(m) = queue_metrics.as_deref() {
                            m.mark_channel_awaiting_idr(params.left_hmd_channel);
                            m.mark_channel_awaiting_idr(params.right_hmd_channel);
                        }
                    }
                    let was_awaiting_pair_idr =
                        left_awaiting_idr_since.is_some() || right_awaiting_idr_since.is_some();
                    let now_idr_check = Instant::now();
                    let drop_left = should_drop_non_keyframe_while_awaiting_idr(
                        &mut left_awaiting_idr_since,
                        left_pkt.is_keyframe,
                        now_idr_check,
                    );
                    let drop_right = should_drop_non_keyframe_while_awaiting_idr(
                        &mut right_awaiting_idr_since,
                        right_pkt.is_keyframe,
                        now_idr_check,
                    );
                    if drop_left || drop_right {
                        // 等待 IDR 产出前丢弃已编出的旧 P 帧，双目同步请求 IDR 保持无限 GOP 参考链一致
                        left_encoder.request_idr();
                        right_encoder.request_idr();
                        if left_awaiting_idr_since.is_none() {
                            left_awaiting_idr_since = Some(now_idr_check);
                        }
                        if right_awaiting_idr_since.is_none() {
                            right_awaiting_idr_since = Some(now_idr_check);
                        }
                        if let Some(m) = queue_metrics.as_deref() {
                            m.mark_channel_awaiting_idr(params.left_hmd_channel);
                            m.mark_channel_awaiting_idr(params.right_hmd_channel);
                        }
                        continue;
                    }
                    let pair_is_keyframe = left_pkt.is_keyframe && right_pkt.is_keyframe;
                    if was_awaiting_pair_idr
                        && left_awaiting_idr_since.is_none()
                        && right_awaiting_idr_since.is_none()
                        && !pair_is_keyframe
                        && let Some(m) = queue_metrics.as_deref()
                    {
                        m.clear_channel_awaiting_idr(params.left_hmd_channel);
                        m.clear_channel_awaiting_idr(params.right_hmd_channel);
                    }

                    let left_hdr = VideoFrameHeader::vr_from_hmd_pose(
                        frame_index,
                        render_quat,
                        render_pos,
                        frozen_left_uv,
                        hmd_pose_ts_ns,
                        pose_age_ms,
                        left_enc_ms,
                        render_duration_ms,
                    );
                    let right_hdr = VideoFrameHeader::vr_from_hmd_pose(
                        frame_index,
                        render_quat,
                        render_pos,
                        frozen_right_uv,
                        hmd_pose_ts_ns,
                        pose_age_ms,
                        right_enc_ms,
                        render_duration_ms,
                    );

                    let Some((left_mux, right_mux)) = encode_vr_pair_mux_or_request_idr(
                        params.left_hmd_channel,
                        &left_hdr,
                        &left_pkt.annex_b_data,
                        params.right_hmd_channel,
                        &right_hdr,
                        &right_pkt.annex_b_data,
                        &mut left_encoder,
                        &mut right_encoder,
                    ) else {
                        continue;
                    };
                    let pair_bytes = left_mux.len() + right_mux.len();

                    match send_media_item_interruptible(
                        &outbound_tx,
                        queue_metrics.as_deref(),
                        MediaOutboundItem::StereoPair {
                            left_channel: params.left_hmd_channel,
                            right_channel: params.right_hmd_channel,
                            is_keyframe: pair_is_keyframe,
                            left: left_mux,
                            right: right_mux,
                        },
                        &stop_bg,
                        &media_gate,
                        params.session_gen,
                    ) {
                        MuxSendOutcome::Sent => {}
                        MuxSendOutcome::DroppedCongested => {
                            tracing::warn!(
                                frame_index,
                                "VR stereo media channel congested; atomically dropping left+right pair and requesting IDR on both eyes"
                            );
                            left_encoder.request_idr();
                            right_encoder.request_idr();
                            let now_drop = Instant::now();
                            left_awaiting_idr_since = Some(now_drop);
                            right_awaiting_idr_since = Some(now_drop);
                            if let Some(m) = queue_metrics.as_deref() {
                                m.mark_channel_awaiting_idr(params.left_hmd_channel);
                                m.mark_channel_awaiting_idr(params.right_hmd_channel);
                            }
                            continue;
                        }
                        MuxSendOutcome::Disconnected => break,
                    }

                    frame_index = frame_index.wrapping_add(1);
                    total_pushed = total_pushed.saturating_add(1);
                    let now = Instant::now();
                    rate_window.record(now, pair_bytes);

                    if !stop_bg.load(Ordering::Acquire)
                        && (total_pushed == 1
                            || last_telemetry_emit.elapsed() >= Duration::from_millis(250))
                    {
                        last_telemetry_emit = now;
                        let (push_fps, push_bitrate_kbps) = rate_window.snapshot(now);
                        last_emitted_fps = push_fps;
                        last_emitted_kbps = push_bitrate_kbps;
                        let _ = telemetry_tx.try_send(WirelessStreamTelemetryUpdate {
                            mode: ActiveStreamingMode::VrStereo,
                            display_id: None,
                            encoder_backend: "Vulkan Video".to_owned(),
                            codec_name: codec_profile_display_name(params.resolved_codec)
                                .to_owned(),
                            visible_width: params.encode_config.src_eye_width,
                            visible_height: params.encode_config.src_eye_height,
                            coded_width: coded_w,
                            coded_height: coded_h,
                            active_video_tracks: 2,
                            push_fps,
                            push_bitrate_kbps,
                            target_bitrate_kbps: current_total_kbps,
                            pushed_frame_count: total_pushed,
                        });
                    }
                }

                // 无论因停流、取消排空、授权世代变更还是底层连接断开退出主循环，
                // 原子关闭接收端并排空队列中尚未取出的全部残留帧，确保所有在途 Swapchain 槽位 100% 归还。
                for rem in frame_queue_bg.close_receiver_and_drain() {
                    emit_completed_openxr_consume(&complete_tx, rem.session_id, rem.in_flight_slots);
                }

                // 若经 `finish_draining_nonblocking` 优雅排空完队列尾帧退出，且未被取消或撤销会话世代，
                // 按序在同一 `outbound_tx` 媒体队列末尾发出拆轨过渡帧与状态回退帧，保证所有 VR 视频帧严格先于拆轨帧到达头显。
                if !stop_bg.load(Ordering::Acquire)
                    && media_gate.is_frame_authorized(params.session_gen)
                    && let Ok(exit_frames) = exit_frames_rx.try_recv()
                    && !exit_frames.is_empty()
                {
                    let _ = send_exit_control_frames_interruptible(
                        &outbound_tx,
                        queue_metrics.as_deref(),
                        exit_frames,
                        &stop_bg,
                        &media_gate,
                        params.session_gen,
                    );
                }
            })
            .map_err(|err| format!("failed to spawn VR stereo streaming thread: {err}"))?;

        Ok(Self {
            frame_queue,
            exit_frames_tx: Some(exit_frames_tx),
            stop_flag,
            left_idr_flag,
            right_idr_flag,
            target_total_bitrate_kbps,
            draining_detached: false,
            thread: Some(thread),
        })
    }

    /// 在线更新 VR 双目总目标码率（kbps），下一帧平滑按双目均分下发至左右眼编码器。
    pub fn update_total_bitrate_kbps(&self, total_kbps: u32) {
        self.target_total_bitrate_kbps
            .store(total_kbps.max(1_000), Ordering::Release);
    }

    /// 递交一帧 OpenXR 双目渲染帧；队列已满或工作线程已停收时返回原帧供调用方立即归还槽位，避免渲染死锁。
    #[allow(clippy::result_large_err)]
    pub fn try_submit_frame(
        &self,
        frame: SubmittedOpenXrFrame,
    ) -> Result<(), SubmittedOpenXrFrame> {
        if self.stop_flag.load(Ordering::Acquire) {
            return Err(frame);
        }
        self.frame_queue.try_push(frame)
    }

    pub fn request_eye_idr(&self, track_index: u8) {
        match track_index {
            0 => self.left_idr_flag.store(true, Ordering::Release),
            1 => self.right_idr_flag.store(true, Ordering::Release),
            _ => {
                self.left_idr_flag.store(true, Ordering::Release);
                self.right_idr_flag.store(true, Ordering::Release);
            }
        }
    }

    /// 优雅排空队列中已提交的最后帧后，在同一出站队列按序补发拆轨过渡帧并退出工作线程；
    /// 同时返回取消句柄供新桌面/VR 流启动或停流时随时截断后台排空线程。
    pub fn finish_draining_nonblocking(
        mut self,
        exit_frames: Vec<Bytes>,
    ) -> (Arc<AtomicBool>, Option<JoinHandle<()>>) {
        if !exit_frames.is_empty()
            && let Some(tx) = self.exit_frames_tx.take()
        {
            let _ = tx.try_send(exit_frames);
        }
        self.draining_detached = true;
        self.frame_queue.close_sender();
        (Arc::clone(&self.stop_flag), self.thread.take())
    }

    /// 通知工作线程退出并取出 `JoinHandle` 交由调用方异步回收，绝不阻塞 Tokio 主事件循环。
    pub fn stop_nonblocking(mut self) -> Option<JoinHandle<()>> {
        self.stop_flag.store(true, Ordering::Release);
        drop(self.exit_frames_tx.take());
        self.frame_queue.close_sender();
        self.thread.take()
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        drop(self.exit_frames_tx.take());
        self.frame_queue.close_sender();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn mock_saturated_for_test() -> Self {
        let frame_queue = Arc::new(VrFrameQueue::new());
        for i in 0..VR_WORKER_FRAME_QUEUE_CAP {
            let dummy = SubmittedOpenXrFrame {
                session_id: 0,
                display_time: MonotonicNs::from_raw_ns(i as i64 + 1),
                layers: Vec::new(),
                in_flight_slots: Vec::new(),
                vulkan_slots: Vec::new(),
                sync_fd: None,
            };
            assert!(frame_queue.try_push(dummy).is_ok());
        }
        Self {
            frame_queue,
            exit_frames_tx: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            left_idr_flag: Arc::new(AtomicBool::new(false)),
            right_idr_flag: Arc::new(AtomicBool::new(false)),
            target_total_bitrate_kbps: Arc::new(AtomicU32::new(60_000)),
            draining_detached: false,
            thread: None,
        }
    }
}

impl Drop for VrStereoWirelessWorker {
    fn drop(&mut self) {
        if !self.draining_detached {
            self.stop_flag.store(true, Ordering::Release);
            drop(self.exit_frames_tx.take());
        }
        self.frame_queue.close_sender();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn dup_owned_fd_cloexec(fd: &OwnedFd) -> Option<OwnedFd> {
    let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(raw) })
    }
}

/// 当左眼存在同步栅栏 FD 时为右眼复制一份独立 `OwnedFd`；复制失败时返回 `Err(())`，
/// 绝不静默降级为无同步栅栏直接读取右眼图像。
fn duplicate_right_eye_sync_fd(left_sync_fd: Option<&OwnedFd>) -> Result<Option<OwnedFd>, ()> {
    duplicate_right_eye_sync_fd_with(left_sync_fd, dup_owned_fd_cloexec)
}

fn duplicate_right_eye_sync_fd_with<T>(
    left_sync_fd: Option<&T>,
    dup_fn: impl FnOnce(&T) -> Option<T>,
) -> Result<Option<T>, ()> {
    match left_sync_fd {
        Some(fd) => dup_fn(fd).map(Some).ok_or(()),
        None => Ok(None),
    }
}

/// 右眼提交失败但左眼已完成 `finish_submitted_frame` 并推进了 DPB 参考状态时，
/// 整对帧不会发往头显，必须强制左眼下一帧输出 IDR 以免无限 GOP 下解码端参考链断裂。
fn mark_vr_dropped_after_left_finish<E: VideoEncoderBackend>(left_encoder: &mut E) {
    left_encoder.request_idr();
}

/// 校验双目 `finish_submitted_frame` 结果：若任一侧失败而整对帧被丢弃未发往头显，
/// 对已推进 DPB 状态的编码器（及失败侧以保障同步恢复）显式请求 IDR。
fn unwrap_vr_encoded_pair_or_request_idr<T, E, Enc: VideoEncoderBackend>(
    left_pkt_res: Result<T, E>,
    right_pkt_res: Result<T, E>,
    left_encoder: &mut Enc,
    right_encoder: &mut Enc,
) -> Option<(T, T)>
where
    E: std::fmt::Debug,
{
    match (left_pkt_res, right_pkt_res) {
        (Ok(left_pkt), Ok(right_pkt)) => Some((left_pkt, right_pkt)),
        (Err(err), right_res) => {
            tracing::warn!(?err, "VR left-eye hardware encode failed");
            if right_res.is_ok() {
                right_encoder.request_idr();
            }
            left_encoder.request_idr();
            None
        }
        (Ok(_), Err(err)) => {
            tracing::warn!(?err, "VR right-eye hardware encode failed");
            left_encoder.request_idr();
            right_encoder.request_idr();
            None
        }
    }
}

/// 封装双目视频 Mux 帧：当左右眼均已完成编码推进 DPB 但任一侧封装失败跳过发送时，
/// 必须对左右双目编码器均调用 `request_idr()` 重建参考链。
#[allow(clippy::too_many_arguments)]
fn encode_vr_pair_mux_or_request_idr<Enc: VideoEncoderBackend>(
    left_channel: u8,
    left_hdr: &VideoFrameHeader,
    left_annex_b: &[u8],
    right_channel: u8,
    right_hdr: &VideoFrameHeader,
    right_annex_b: &[u8],
    left_encoder: &mut Enc,
    right_encoder: &mut Enc,
) -> Option<(Bytes, Bytes)> {
    let left_mux = match encode_video_mux_frame(left_channel, left_hdr, left_annex_b) {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(
                ?err,
                "VR left-eye mux frame encode failed; dropping stereo pair and requesting IDR on both eyes"
            );
            left_encoder.request_idr();
            right_encoder.request_idr();
            return None;
        }
    };
    let right_mux = match encode_video_mux_frame(right_channel, right_hdr, right_annex_b) {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(
                ?err,
                "VR right-eye mux frame encode failed; dropping stereo pair and requesting IDR on both eyes"
            );
            left_encoder.request_idr();
            right_encoder.request_idr();
            return None;
        }
    };
    Some((left_mux, right_mux))
}

/// 封装单路桌面视频 Mux 帧：若已完成硬编推进 DPB 但封装失败跳过发送，立即请求下一帧 IDR。
fn encode_desktop_mux_or_request_idr<Enc: VideoEncoderBackend>(
    channel: u8,
    header: &VideoFrameHeader,
    annex_b: &[u8],
    encoder: &mut Enc,
) -> Option<Bytes> {
    match encode_video_mux_frame(channel, header, annex_b) {
        Ok(b) => Some(b),
        Err(err) => {
            tracing::warn!(
                ?err,
                "desktop mux frame encode failed; dropping encoded frame and requesting IDR"
            );
            encoder.request_idr();
            None
        }
    }
}

/// 收到头显 IDR 请求后等待编码器真正产出关键帧的最长丢 P 帧保护窗口，
/// 防止极端驱动未标记 keyframe 时永久卡死发包。
const AWAITING_IDR_MAX_DROP_WINDOW: Duration = Duration::from_secs(1);

fn should_drop_non_keyframe_while_awaiting_idr(
    awaiting_since: &mut Option<Instant>,
    is_keyframe: bool,
    now: Instant,
) -> bool {
    let Some(since) = *awaiting_since else {
        return false;
    };
    if is_keyframe {
        *awaiting_since = None;
        return false;
    }
    if now.saturating_duration_since(since) >= AWAITING_IDR_MAX_DROP_WINDOW {
        *awaiting_since = None;
        return false;
    }
    true
}

fn resolve_eye_texture_desc(
    submitted: &SubmittedOpenXrFrame,
    view: &pico_ipc::render::ProjectionViewDesc,
) -> Option<(PreprocessTextureViewDesc, (u32, u32))> {
    let (_, slot_idx, vk_sc) = submitted
        .vulkan_slots
        .iter()
        .find(|(sc_id, _, _)| *sc_id == view.sub_image.swapchain_id)?;
    let image = vk_sc.slot_image(*slot_idx)?;
    let cached_view = vk_sc.slot_image_view(*slot_idx, view.sub_image.array_index);
    let vk_format = vk::Format::from_raw(vk_sc.format as i32);
    let src_rect = if view.sub_image.width > 0 && view.sub_image.height > 0 {
        PreprocessSourceRect::from_pixels(
            view.sub_image.x,
            view.sub_image.y,
            view.sub_image.width,
            view.sub_image.height,
            vk_sc.width,
            vk_sc.height,
        )
    } else {
        PreprocessSourceRect::FULL
    };
    Some((
        PreprocessTextureViewDesc {
            image,
            cached_view,
            format: vk_format,
            array_layer: view.sub_image.array_index,
            src_rect,
            current_layout: vk::ImageLayout::GENERAL,
        },
        (vk_sc.width, vk_sc.height),
    ))
}

fn sanitize_header_foveation_uv(
    uv: [f32; 2],
    render_width: u32,
    render_height: u32,
) -> [f32; 2] {
    let u = if uv[0].is_finite() && (uv[0] != 0.0 || uv[1] != 0.0) {
        uv[0].clamp(0.1875, 0.8125)
    } else {
        0.5
    };
    let v = if uv[1].is_finite() && (uv[0] != 0.0 || uv[1] != 0.0) {
        uv[1].clamp(0.1875, 0.8125)
    } else {
        0.5
    };
    [
        snap_foveation_uv_for_render_dim(u, render_width),
        snap_foveation_uv_for_render_dim(v, render_height),
    ]
}

fn normalize_unit_quat_opt(q: [f32; 4]) -> Option<[f32; 4]> {
    if !q.iter().all(|v| v.is_finite()) {
        return None;
    }
    let norm_sq = f64::from(q[0]).powi(2)
        + f64::from(q[1]).powi(2)
        + f64::from(q[2]).powi(2)
        + f64::from(q[3]).powi(2);
    if norm_sq <= 0.5 || !norm_sq.is_finite() {
        return None;
    }
    let norm = norm_sq.sqrt();
    Some([
        (f64::from(q[0]) / norm) as f32,
        (f64::from(q[1]) / norm) as f32,
        (f64::from(q[2]) / norm) as f32,
        (f64::from(q[3]) / norm) as f32,
    ])
}

pub(crate) fn extract_vr_render_pose(
    left_view: &pico_ipc::render::ProjectionViewDesc,
    right_view: &pico_ipc::render::ProjectionViewDesc,
    pose_snap: &VrRenderPoseSnapshot,
) -> ([f32; 4], [f32; 3]) {
    if let Some(quat) = normalize_unit_quat_opt(left_view.orientation_xyzw) {
        let lp = left_view.position_xyz;
        let rp = right_view.position_xyz;
        let pos = if lp.iter().all(|v| v.is_finite()) && rp.iter().all(|v| v.is_finite()) {
            [
                0.5 * (lp[0] + rp[0]),
                0.5 * (lp[1] + rp[1]),
                0.5 * (lp[2] + rp[2]),
            ]
        } else {
            pose_snap.hmd_pos_xyz
        };
        return (quat, pos);
    }
    (pose_snap.hmd_quat_xyzw, pose_snap.hmd_pos_xyz)
}

fn resolve_vr_render_pose_and_timestamps(
    layer_head_pose: Option<&pico_ipc::render::RenderHeadPoseDesc>,
    left_view: &pico_ipc::render::ProjectionViewDesc,
    right_view: &pico_ipc::render::ProjectionViewDesc,
    pose_snap: &VrRenderPoseSnapshot,
    display_time_ns: i64,
) -> ([f32; 4], [f32; 3], u64, i64) {
    if let Some(hp) = layer_head_pose
        && let Some(quat) = normalize_unit_quat_opt(hp.orientation_xyzw)
    {
        let pos = if hp.position_xyz.iter().all(|v| v.is_finite()) {
            hp.position_xyz
        } else {
            pose_snap.hmd_pos_xyz
        };
        let ts_ns = if hp.hmd_timestamp_ns > 0 {
            hp.hmd_timestamp_ns
        } else if pose_snap.valid && pose_snap.hmd_timestamp_ns > 0 {
            pose_snap.hmd_timestamp_ns
        } else {
            display_time_ns.max(0) as u64
        };
        let host_ns = if hp.host_sample_time_ns > 0 {
            hp.host_sample_time_ns
        } else if pose_snap.valid && pose_snap.host_received_at_ns > 0 {
            pose_snap.host_received_at_ns
        } else {
            0
        };
        return (quat, pos, ts_ns, host_ns);
    }

    let (quat, pos) = extract_vr_render_pose(left_view, right_view, pose_snap);
    let ts_ns = if pose_snap.valid && pose_snap.hmd_timestamp_ns > 0 {
        pose_snap.hmd_timestamp_ns
    } else {
        display_time_ns.max(0) as u64
    };
    let host_ns = if pose_snap.valid && pose_snap.host_received_at_ns > 0 {
        pose_snap.host_received_at_ns
    } else {
        0
    };
    (quat, pos, ts_ns, host_ns)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MuxSendOutcome {
    Sent,
    DroppedCongested,
    Disconnected,
}

fn send_exit_control_frames_interruptible(
    outbound_tx: &mpsc::Sender<MediaOutboundItem>,
    queue_metrics: Option<&SendQueueMetrics>,
    frames: Vec<Bytes>,
    stop_flag: &AtomicBool,
    media_gate: &MediaSessionGate,
    session_gen: u64,
) -> bool {
    let mut item = MediaOutboundItem::ExitControlFrames(frames);
    let mut waited_ms: u32 = 0;
    for _ in 0..500 {
        if stop_flag.load(Ordering::Acquire) || !media_gate.is_frame_authorized(session_gen) {
            return false;
        }
        match outbound_tx.try_send(item) {
            Ok(()) => {
                if waited_ms > 0
                    && let Some(metrics) = queue_metrics
                {
                    metrics.record_wait_ms(waited_ms);
                }
                return true;
            }
            Err(mpsc::error::TrySendError::Full(returned)) => {
                item = returned;
                thread::sleep(Duration::from_millis(2));
                waited_ms = waited_ms.saturating_add(2);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
    false
}

fn send_media_item_interruptible(
    outbound_tx: &mpsc::Sender<MediaOutboundItem>,
    queue_metrics: Option<&SendQueueMetrics>,
    mut item: MediaOutboundItem,
    stop_flag: &AtomicBool,
    media_gate: &MediaSessionGate,
    session_gen: u64,
) -> MuxSendOutcome {
    let mut waited_ms: u32 = 0;
    for _ in 0..25 {
        if stop_flag.load(Ordering::Acquire) || !media_gate.is_frame_authorized(session_gen) {
            return MuxSendOutcome::Disconnected;
        }
        match outbound_tx.try_send(item) {
            Ok(()) => {
                if waited_ms > 0
                    && let Some(metrics) = queue_metrics
                {
                    metrics.record_wait_ms(waited_ms);
                }
                return MuxSendOutcome::Sent;
            }
            Err(mpsc::error::TrySendError::Full(returned)) => {
                item = returned;
                thread::sleep(Duration::from_millis(2));
                waited_ms = waited_ms.saturating_add(2);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return MuxSendOutcome::Disconnected,
        }
    }
    // 发送缓冲持续拥塞时原子丢弃该媒体项（单帧或双目成对帧）而不阻塞或死锁线程，上报背压信号给 ABR 控制器并由调用方触发下一帧 IDR 保参考链完整
    if let Some(metrics) = queue_metrics {
        metrics.record_wait_ms(waited_ms);
        metrics.record_drop();
    }
    MuxSendOutcome::DroppedCongested
}

struct RateWindow {
    samples: VecDeque<(Instant, usize)>,
}

impl RateWindow {
    const WINDOW: Duration = Duration::from_secs(1);

    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(128),
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&(front_ts, _)) = self.samples.front() {
            if now.saturating_duration_since(front_ts) > Self::WINDOW {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn record(&mut self, now: Instant, bytes: usize) {
        self.samples.push_back((now, bytes));
        self.prune(now);
    }

    fn snapshot(&mut self, now: Instant) -> (f32, u32) {
        self.prune(now);
        let Some(&(first, _)) = self.samples.front() else {
            return (0.0, 0);
        };
        let Some(&(last, _)) = self.samples.back() else {
            return (0.0, 0);
        };
        if now.saturating_duration_since(last) > Self::WINDOW {
            self.samples.clear();
            return (0.0, 0);
        }
        let total_bytes: usize = self.samples.iter().map(|(_, b)| *b).sum();
        if self.samples.len() == 1 {
            return (1.0, ((total_bytes as u64) * 8 / 1_000) as u32);
        }
        let sample_span = last.saturating_duration_since(first).as_secs_f64();
        let elapsed_since_first = now.saturating_duration_since(first).as_secs_f64();
        let span_s = elapsed_since_first.max(sample_span).max(0.05);
        let fps = ((self.samples.len() - 1) as f64 / span_s).clamp(0.0, 240.0) as f32;
        let kbps = (((total_bytes as f64) * 8.0) / span_s / 1_000.0).clamp(0.0, f64::from(u32::MAX))
            as u32;
        (fps, kbps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preprocess::VideoColorRange;
    use crate::video_encoder::bitstream_verifier::LocalBitstreamVerifierSink;
    use crate::video_encoder::{EncodedVideoPacket, VideoEncoderError};
    use pico_ipc::control::VideoEncoderBackendKind;
    use pico_protocol::frame::MAX_FRAME_PAYLOAD_LEN;

    struct MockVideoEncoder {
        cfg: VideoEncoderConfig,
        force_idr_next: bool,
        idr_requests: usize,
    }

    impl MockVideoEncoder {
        fn new() -> Self {
            Self {
                cfg: VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, 640, 384, 90, 20_000_000),
                force_idr_next: false,
                idr_requests: 0,
            }
        }
    }

    impl VideoEncoderBackend for MockVideoEncoder {
        fn backend_kind(&self) -> VideoEncoderBackendKind {
            VideoEncoderBackendKind::VulkanVideo
        }

        fn config(&self) -> VideoEncoderConfig {
            self.cfg
        }

        fn request_idr(&mut self) {
            self.force_idr_next = true;
            self.idr_requests += 1;
        }

        fn update_bitrate(&mut self, bitrate_bps: u64) -> Result<(), VideoEncoderError> {
            self.cfg.bitrate_bps = bitrate_bps;
            Ok(())
        }

        fn reconfigure(
            &mut self,
            width: u32,
            height: u32,
            fps: u32,
        ) -> Result<(), VideoEncoderError> {
            self.cfg.width = width;
            self.cfg.height = height;
            self.cfg.fps = fps;
            Ok(())
        }

        fn prepare_input_target(&mut self) -> crate::preprocess::VideoPlaneCopyTarget {
            crate::preprocess::VideoPlaneCopyTarget {
                multiplanar_image: vk::Image::null(),
                direct_y_view: None,
                direct_uv_view: None,
                target_queue_family: 0,
                signal_semaphore: None,
            }
        }

        fn encode_prepared_frame(
            &mut self,
            _pts_ns: i64,
        ) -> Result<EncodedVideoPacket, VideoEncoderError> {
            Err(VideoEncoderError::Unsupported("mock".to_owned()))
        }
    }

    fn dummy_vr_header(frame_index: u32) -> VideoFrameHeader {
        VideoFrameHeader::vr_from_hmd_pose(
            frame_index,
            [0.0, 0.0, 0.0, 1.0],
            [0.0, 1.5, 0.0],
            [0.0, 0.0],
            1_000_000,
            1,
            2,
            3_000,
        )
    }

    #[test]
    fn vr_dropped_frame_branches_request_idr_on_advanced_encoders() {
        // 1) 右眼 submit_frame_async / submit_prepared_frame 失败并回收左眼后：左眼必须请求 IDR
        let mut left = MockVideoEncoder::new();
        assert!(!left.force_idr_next);
        mark_vr_dropped_after_left_finish(&mut left);
        assert!(left.force_idr_next);
        assert_eq!(left.idr_requests, 1);

        // 2) 双目 finish_submitted_frame 后左失败右成功：右眼已推进 DPB 必须请求 IDR（双眼均恢复）
        let mut left = MockVideoEncoder::new();
        let mut right = MockVideoEncoder::new();
        let res = unwrap_vr_encoded_pair_or_request_idr::<u32, &str, _>(
            Err("left encode error"),
            Ok(42),
            &mut left,
            &mut right,
        );
        assert!(res.is_none());
        assert!(left.force_idr_next);
        assert!(right.force_idr_next);

        // 3) 双目 finish_submitted_frame 后左成功右失败：左眼已推进 DPB 必须请求 IDR（双眼均恢复）
        let mut left = MockVideoEncoder::new();
        let mut right = MockVideoEncoder::new();
        let res = unwrap_vr_encoded_pair_or_request_idr::<u32, &str, _>(
            Ok(42),
            Err("right encode error"),
            &mut left,
            &mut right,
        );
        assert!(res.is_none());
        assert!(left.force_idr_next);
        assert!(right.force_idr_next);

        // 4) 双目均成功但封装跳过（左眼或右眼超限失败）：左右双目必须同时请求 IDR
        let oversized = vec![0xAAu8; MAX_FRAME_PAYLOAD_LEN + 1];
        let small = [0u8, 0, 0, 1, 0x40];
        let hdr = dummy_vr_header(7);

        let mut left = MockVideoEncoder::new();
        let mut right = MockVideoEncoder::new();
        let mux_left_fail = encode_vr_pair_mux_or_request_idr(
            5, &hdr, &oversized, 7, &hdr, &small, &mut left, &mut right,
        );
        assert!(mux_left_fail.is_none());
        assert!(left.force_idr_next);
        assert!(right.force_idr_next);

        let mut left = MockVideoEncoder::new();
        let mut right = MockVideoEncoder::new();
        let mux_right_fail = encode_vr_pair_mux_or_request_idr(
            5, &hdr, &small, 7, &hdr, &oversized, &mut left, &mut right,
        );
        assert!(mux_right_fail.is_none());
        assert!(left.force_idr_next);
        assert!(right.force_idr_next);

        // 5) 桌面单路封装跳过：桌面编码器必须请求 IDR
        let mut desktop = MockVideoEncoder::new();
        let desktop_hdr = VideoFrameHeader::desktop(1, 1_000, 10, 2);
        assert!(
            encode_desktop_mux_or_request_idr(5, &desktop_hdr, &oversized, &mut desktop).is_none()
        );
        assert!(desktop.force_idr_next);

        // 6) 发送通道满拥塞时 send_media_item_interruptible 必须原子返回 DroppedCongested（触发 IDR）并上报背压指标给 ABR；
        //    当通道仅剩 1 个空位时，StereoPair 必须左右眼原子成对入队，绝不出现“左发右丢”
        let gate = Arc::new(MediaSessionGate::new());
        let grant = gate.grant();
        let stop = AtomicBool::new(false);
        let metrics = SendQueueMetrics::new();
        let (tx, mut rx) = mpsc::channel::<MediaOutboundItem>(1);
        let pair_outcome = send_media_item_interruptible(
            &tx,
            Some(&metrics),
            MediaOutboundItem::StereoPair {
                left_channel: 5,
                right_channel: 7,
                is_keyframe: true,
                left: Bytes::from_static(b"left-eye-0"),
                right: Bytes::from_static(b"right-eye-0"),
            },
            &stop,
            &gate,
            grant.generation(),
        );
        assert_eq!(pair_outcome, MuxSendOutcome::Sent);

        let congested_outcome = send_media_item_interruptible(
            &tx,
            Some(&metrics),
            MediaOutboundItem::StereoPair {
                left_channel: 5,
                right_channel: 7,
                is_keyframe: false,
                left: Bytes::from_static(b"left-eye-1"),
                right: Bytes::from_static(b"right-eye-1"),
            },
            &stop,
            &gate,
            grant.generation(),
        );
        assert_eq!(congested_outcome, MuxSendOutcome::DroppedCongested);
        let snap = metrics.take_snapshot(1, 1);
        assert_eq!(snap.total_dropped_frames, 1);
        assert!(snap.max_wait_ms >= 50);

        match rx.try_recv().expect("must pop atomic stereo pair 0") {
            MediaOutboundItem::StereoPair { left, right, .. } => {
                assert_eq!(left, Bytes::from_static(b"left-eye-0"));
                assert_eq!(right, Bytes::from_static(b"right-eye-0"));
            }
            other => panic!("expected StereoPair, got {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "dropped pair 1 must leave zero half-sent eye frames"
        );
    }

    #[test]
    fn duplicate_right_eye_sync_fd_fails_closed_when_dup_fails() {
        let none_res = duplicate_right_eye_sync_fd_with::<u32>(None, |_| Some(99));
        assert_eq!(none_res, Ok(None));

        let ok_res = duplicate_right_eye_sync_fd_with(Some(&7u32), |&v| Some(v + 1));
        assert_eq!(ok_res, Ok(Some(8)));

        let err_res = duplicate_right_eye_sync_fd_with(Some(&7u32), |_| None);
        assert_eq!(err_res, Err(()));
    }

    #[test]
    fn vr_dropped_frame_real_gpu_encoder_recovers_reference_chain_with_idr() {
        let Ok(ctx) = VulkanGpuContext::new_default() else {
            eprintln!("[skip] no Vulkan GPU available");
            return;
        };
        if !ctx.supports_vulkan_video_h265() {
            eprintln!("[skip] Vulkan Video HEVC unsupported");
            return;
        }

        let width = 640u32;
        let height = 384u32;
        let mut cfg =
            VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, width, height, 90, 10_000_000)
                .with_color_range(VideoColorRange::Limited);
        // 复现 VR 双目无限 GOP 配置
        cfg.gop_size = 0;

        let mut left_encoder =
            VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("create left encoder");
        let mut right_encoder =
            VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("create right encoder");
        let mut left_pre = FramePreprocessPass::new(
            Arc::clone(&ctx),
            width,
            height,
            PreprocessOutputFormat::Nv12,
        )
        .expect("create left preprocess");
        let mut right_pre = FramePreprocessPass::new(
            Arc::clone(&ctx),
            width,
            height,
            PreprocessOutputFormat::Nv12,
        )
        .expect("create right preprocess");

        let rgba = [120u8, 60, 200, 255].repeat((width * height) as usize);
        let uploaded = left_pre
            .upload_cpu_pixels(&rgba, width, height, width * 4, vk::Format::R8G8B8A8_UNORM)
            .expect("upload test texture");
        let input = PreprocessInputSource::Single {
            source: PreprocessTextureViewDesc {
                image: uploaded.image,
                cached_view: Some(uploaded.view),
                format: uploaded.format,
                array_layer: 0,
                src_rect: PreprocessSourceRect::FULL,
                current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            },
            swap_rb: false,
            flip_y: false,
        };

        let encode_pair = |pts_ns: i64,
                           le: &mut VulkanVideoBackend,
                           re: &mut VulkanVideoBackend,
                           lp: &mut FramePreprocessPass,
                           rp: &mut FramePreprocessPass| {
            let lt = le.prepare_input_target();
            let rt = re.prepare_input_target();
            let mut l_pend = lp
                .submit_frame_async(&input, None, None, Some(lt))
                .expect("left preprocess");
            let l_in = le.submit_prepared_frame(pts_ns).expect("left submit");
            let mut r_pend = rp
                .submit_frame_async(&input, None, None, Some(rt))
                .expect("right preprocess");
            let r_in = re.submit_prepared_frame(pts_ns).expect("right submit");
            let l_pkt = le.finish_submitted_frame(l_in).expect("left finish");
            l_pend.mark_gpu_completed();
            drop(l_pend);
            let r_pkt = re.finish_submitted_frame(r_in).expect("right finish");
            r_pend.mark_gpu_completed();
            drop(r_pend);
            (l_pkt, r_pkt)
        };

        // 帧 0：首帧双目 IDR（发送给头显）
        let (l0, r0) = encode_pair(
            0,
            &mut left_encoder,
            &mut right_encoder,
            &mut left_pre,
            &mut right_pre,
        );
        assert!(l0.is_keyframe && r0.is_keyframe);
        assert!(!left_encoder.is_force_idr_pending());
        assert!(!right_encoder.is_force_idr_pending());

        // 帧 1：无限 GOP 下的 P 帧，完成后因封装跳过被丢弃未发往头显
        let (l1, r1) = encode_pair(
            11_111_111,
            &mut left_encoder,
            &mut right_encoder,
            &mut left_pre,
            &mut right_pre,
        );
        assert!(!l1.is_keyframe && !r1.is_keyframe);
        let hdr = dummy_vr_header(1);
        let oversized = vec![0x55u8; MAX_FRAME_PAYLOAD_LEN + 1];
        assert!(
            encode_vr_pair_mux_or_request_idr(
                5,
                &hdr,
                &l1.annex_b_data,
                7,
                &hdr,
                &oversized,
                &mut left_encoder,
                &mut right_encoder,
            )
            .is_none()
        );
        assert!(
            left_encoder.is_force_idr_pending(),
            "left encoder must mark force_idr_next after dropped stereo pair"
        );
        assert!(
            right_encoder.is_force_idr_pending(),
            "right encoder must mark force_idr_next after dropped stereo pair"
        );

        // 帧 2：下一帧必须自动输出 IDR 重建参考链，丢弃帧 1 后 `[f0, f2]` 可独立解码无错
        let (l2, r2) = encode_pair(
            22_222_222,
            &mut left_encoder,
            &mut right_encoder,
            &mut left_pre,
            &mut right_pre,
        );
        assert!(l2.is_keyframe, "left eye frame after drop must be IDR");
        assert!(r2.is_keyframe, "right eye frame after drop must be IDR");

        if LocalBitstreamVerifierSink::ffmpeg_available() {
            for (eye_name, p0, p2) in [("left", l0, l2), ("right", r0, r2)] {
                let mut sink = LocalBitstreamVerifierSink::new();
                sink.push(p0);
                sink.push(p2);
                let decoded = sink
                    .verify_with_ffmpeg()
                    .unwrap_or_else(|e| panic!("{eye_name} stream failed to decode: {e}"));
                assert_eq!(decoded.frames.len(), 2);
                assert!(
                    !decoded.ffmpeg_stderr.contains("[hevc @"),
                    "{eye_name} ffmpeg reported HEVC error: {}",
                    decoded.ffmpeg_stderr
                );
            }
        }
    }

    #[test]
    fn vr_worker_draining_flushes_queued_tail_frames_before_exit_frames_and_honors_cancel_flag() {
        use pico_ipc::render::{ProjectionLayerDesc, ProjectionViewDesc, SwapchainSubImageRect};

        let Ok(ctx) = VulkanGpuContext::new_default() else {
            eprintln!("[skip] no Vulkan GPU available");
            return;
        };
        if !ctx.supports_vulkan_video_h264() {
            eprintln!("[skip] Vulkan Video H.264 unsupported");
            return;
        }

        let sc_imgs = Arc::new(
            ctx.allocate_swapchain(
                320,
                320,
                vk::Format::R8G8B8A8_UNORM.as_raw() as u32,
                1,
                1,
                0x10,
                3,
            )
            .expect("allocate test swapchain"),
        );
        let make_frame = |slot_idx: u32, ts_ns: i64| SubmittedOpenXrFrame {
            session_id: 1,
            display_time: MonotonicNs::from_raw_ns(ts_ns),
            layers: vec![ProjectionLayerDesc {
                views: vec![
                    ProjectionViewDesc {
                        sub_image: SwapchainSubImageRect {
                            swapchain_id: 10,
                            x: 0,
                            y: 0,
                            width: 320,
                            height: 320,
                            array_index: 0,
                        },
                        orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                        position_xyz: [-0.032, 1.6, 0.0],
                        fov_radians: [-0.8, 0.8, 0.8, -0.8],
                    },
                    ProjectionViewDesc {
                        sub_image: SwapchainSubImageRect {
                            swapchain_id: 10,
                            x: 0,
                            y: 0,
                            width: 320,
                            height: 320,
                            array_index: 0,
                        },
                        orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                        position_xyz: [0.032, 1.6, 0.0],
                        fov_radians: [-0.8, 0.8, 0.8, -0.8],
                    },
                ],
                render_head_pose: None,
            }],
            in_flight_slots: vec![(10, slot_idx)],
            vulkan_slots: vec![(10, slot_idx, Arc::clone(&sc_imgs))],
            sync_fd: None,
        };

        // 1) 队列中积压 3 帧尾帧时立即 finish_draining_nonblocking：
        //    3 对左右眼视频帧（共 6 个 MuxFrame）必须全部先于退出拆轨控制帧写入 outbound_tx
        let gate = Arc::new(MediaSessionGate::new());
        let grant = gate.grant();
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<MediaOutboundItem>(64);
        let (_pose_tx, pose_rx) = watch::channel(VrRenderPoseSnapshot::default());
        let (complete_tx, mut complete_rx) = mpsc::channel(32);
        let (tele_tx, _tele_rx) = mpsc::channel(16);

        let params = VrStereoWorkerParams {
            session_gen: grant.generation(),
            left_hmd_channel: 5,
            right_hmd_channel: 7,
            encode_config: VrStereoEncodeConfig {
                src_eye_width: 320,
                src_eye_height: 320,
                refresh_rate: 90,
                total_bitrate_mbps: 20,
                preferred_codec: VideoCodecProfile::H264,
                ..VrStereoEncodeConfig::default()
            },
            resolved_codec: VideoCodecProfile::H264,
        };

        let worker = VrStereoWirelessWorker::start(
            Arc::clone(&ctx),
            params,
            Arc::clone(&gate),
            outbound_tx,
            None,
            pose_rx.clone(),
            complete_tx.clone(),
            tele_tx.clone(),
        )
        .expect("start VR worker");

        for i in 0..3u32 {
            assert!(
                worker
                    .try_submit_frame(make_frame(i, i64::from(i + 1) * 11_111_111))
                    .is_ok()
            );
        }
        let exit_tr = Bytes::from_static(b"EXIT_TRANSITION_CH1");
        let exit_st = Bytes::from_static(b"EXIT_STANDBY_CH1");
        let (cancel_flag, handle) =
            worker.finish_draining_nonblocking(vec![exit_tr.clone(), exit_st.clone()]);
        assert!(
            !cancel_flag.load(Ordering::Acquire),
            "finish_draining_nonblocking must not trip stop_flag on Drop"
        );
        handle.expect("worker join handle").join().unwrap();

        let flatten_item = |item: MediaOutboundItem, out: &mut Vec<Bytes>| match item {
            MediaOutboundItem::Single(b) => out.push(b),
            MediaOutboundItem::VideoSingle { frame, .. } => out.push(frame),
            MediaOutboundItem::StereoPair { left, right, .. } => {
                out.push(left);
                out.push(right);
            }
            MediaOutboundItem::ExitControlFrames(frames) => out.extend(frames),
        };
        let mut drained = Vec::new();
        while let Ok(item) = outbound_rx.try_recv() {
            flatten_item(item, &mut drained);
        }
        assert_eq!(
            drained.len(),
            8,
            "3 stereo pairs (6 video frames) + 2 exit Ch1 frames must all flush in exact order"
        );
        assert_eq!(drained[6], exit_tr);
        assert_eq!(drained[7], exit_st);
        for (idx, video_pkt) in drained[..6].iter().enumerate() {
            let expected_ch = if idx % 2 == 0 { 5u8 } else { 7u8 };
            assert_eq!(
                video_pkt[0], expected_ch,
                "video frame #{idx} must arrive on channel {expected_ch} before exit Transition"
            );
        }

        // 2) 取消句柄置 true 时（模拟桌面流立即复用 Ch 0x05 启动），后台排空线程必须被截断且不补发旧退出帧，
        //    同时未编码残留尾帧的 in_flight_slots 也必须全部通过 complete_tx 归还
        let mut completed_part1 = Vec::new();
        while let Ok(done) = complete_rx.try_recv() {
            completed_part1.extend(done.in_flight_slots);
        }
        assert_eq!(
            completed_part1,
            vec![(10, 0), (10, 1), (10, 2)],
            "graceful draining must return all 3 encoded slots"
        );

        let (outbound_tx2, mut outbound_rx2) = mpsc::channel::<MediaOutboundItem>(64);
        let worker2 = VrStereoWirelessWorker::start(
            Arc::clone(&ctx),
            params,
            Arc::clone(&gate),
            outbound_tx2,
            None,
            pose_rx.clone(),
            complete_tx.clone(),
            tele_tx.clone(),
        )
        .expect("start VR worker 2");
        for i in 0..3u32 {
            let _ = worker2.try_submit_frame(make_frame(i, i64::from(i + 1) * 11_111_111));
        }
        let stale_exit = Bytes::from_static(b"STALE_EXIT_MUST_NOT_SEND");
        let (cancel_flag2, handle2) = worker2.finish_draining_nonblocking(vec![stale_exit.clone()]);
        cancel_flag2.store(true, Ordering::Release);
        handle2.expect("worker2 join handle").join().unwrap();

        let mut drained2 = Vec::new();
        while let Ok(item) = outbound_rx2.try_recv() {
            flatten_item(item, &mut drained2);
        }
        assert!(
            !drained2.contains(&stale_exit),
            "cancelled draining worker must never emit stale exit frames"
        );
        let mut completed_part2 = Vec::new();
        while let Ok(done) = complete_rx.try_recv() {
            completed_part2.extend(done.in_flight_slots);
        }
        assert_eq!(
            completed_part2,
            vec![(10, 0), (10, 1), (10, 2)],
            "cancelled draining worker must still return every queued frame's in_flight_slots"
        );

        // 3) 直接 stop() 以及会话授权世代撤销退出时，队列中未取出的残留帧也必须 100% 归还 in_flight_slots，
        //    且线程退出后迟到的 try_submit_frame 必须返回 Err(frame) 交调用方立即释放
        let (outbound_tx3, _outbound_rx3) = mpsc::channel::<MediaOutboundItem>(64);
        let worker3 = VrStereoWirelessWorker::start(
            Arc::clone(&ctx),
            params,
            Arc::clone(&gate),
            outbound_tx3,
            None,
            pose_rx.clone(),
            complete_tx.clone(),
            tele_tx.clone(),
        )
        .expect("start VR worker 3");
        for i in 0..3u32 {
            assert!(
                worker3
                    .try_submit_frame(make_frame(i, i64::from(i + 1) * 11_111_111))
                    .is_ok()
            );
        }
        worker3.stop();
        let mut completed_part3 = Vec::new();
        while let Ok(done) = complete_rx.try_recv() {
            completed_part3.extend(done.in_flight_slots);
        }
        assert_eq!(
            completed_part3,
            vec![(10, 0), (10, 1), (10, 2)],
            "worker.stop() must return all queued frames' in_flight_slots"
        );

        let (outbound_tx4, _outbound_rx4) = mpsc::channel::<MediaOutboundItem>(64);
        let worker4 = VrStereoWirelessWorker::start(
            Arc::clone(&ctx),
            params,
            Arc::clone(&gate),
            outbound_tx4,
            None,
            pose_rx,
            complete_tx,
            tele_tx,
        )
        .expect("start VR worker 4");
        let mut accounted_part4 = Vec::new();
        drop(grant);
        for i in 0..3u32 {
            if let Err(rejected) =
                worker4.try_submit_frame(make_frame(i, i64::from(i + 1) * 11_111_111))
            {
                accounted_part4.extend(rejected.in_flight_slots);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while accounted_part4.len() < 3 && Instant::now() < deadline {
            if let Ok(done) = complete_rx.try_recv() {
                accounted_part4.extend(done.in_flight_slots);
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
        accounted_part4.sort_unstable();
        assert_eq!(
            accounted_part4,
            vec![(10, 0), (10, 1), (10, 2)],
            "grant revocation alone must drain all accepted frames without calling stop()"
        );
        // 工作线程因授权撤销自行退出后，即便调用方尚未调用 stop()，后续 try_submit_frame 也必须原样退回 Err(frame)
        let late_rejected = worker4
            .try_submit_frame(make_frame(9, 99_999_999))
            .expect_err("exited worker must reject late frame submission");
        assert_eq!(late_rejected.in_flight_slots, vec![(10, 9)]);
        worker4.stop();
    }

    #[test]
    fn vr_frame_queue_drains_unpopped_frames_and_rejects_late_pushes_atomically() {
        let queue = VrFrameQueue::new();
        let make_stub_frame = |slot_idx: u32| SubmittedOpenXrFrame {
            session_id: 77,
            display_time: MonotonicNs::from_raw_ns(1_000_000),
            layers: Vec::new(),
            in_flight_slots: vec![(10, slot_idx), (11, slot_idx)],
            vulkan_slots: Vec::new(),
            sync_fd: None,
        };

        for slot_idx in 0..4u32 {
            assert!(queue.try_push(make_stub_frame(slot_idx)).is_ok());
        }
        // 容量上限 4，第 5 帧原样退回
        let overflow = queue.try_push(make_stub_frame(99)).unwrap_err();
        assert_eq!(overflow.in_flight_slots, vec![(10, 99), (11, 99)]);

        // 取出第 0 帧后模拟工作线程退出并 close_receiver_and_drain
        let first = queue.recv_timeout(Duration::from_millis(5)).unwrap();
        assert_eq!(first.in_flight_slots, vec![(10, 0), (11, 0)]);

        let (complete_tx, mut complete_rx) = mpsc::channel(8);
        for rem in queue.close_receiver_and_drain() {
            emit_completed_openxr_consume(&complete_tx, rem.session_id, rem.in_flight_slots);
        }

        // 关闭接收端后任何并发/迟到 try_push 必须原子返回 Err(frame)，绝不滞留队列
        let late = queue.try_push(make_stub_frame(88)).unwrap_err();
        assert_eq!(late.in_flight_slots, vec![(10, 88), (11, 88)]);

        let mut returned = Vec::new();
        while let Ok(done) = complete_rx.try_recv() {
            assert_eq!(done.session_id, 77);
            returned.push(done.in_flight_slots);
        }
        assert_eq!(
            returned,
            vec![
                vec![(10, 1), (11, 1)],
                vec![(10, 2), (11, 2)],
                vec![(10, 3), (11, 3)],
            ]
        );
    }

    #[test]
    fn awaiting_idr_drops_delta_frames_until_keyframe_or_safety_window() {
        let t0 = Instant::now();
        let mut awaiting: Option<Instant> = None;

        // 正常状态不丢非关键帧
        assert!(!should_drop_non_keyframe_while_awaiting_idr(
            &mut awaiting,
            false,
            t0
        ));

        // 收到 IDR 请求进入 awaiting_idr：丢弃在途旧 Delta P 帧
        awaiting = Some(t0);
        assert!(should_drop_non_keyframe_while_awaiting_idr(
            &mut awaiting,
            false,
            t0 + Duration::from_millis(20)
        ));
        assert!(awaiting.is_some());

        // 关键帧到达：放行并立刻清除 awaiting_idr 标志
        assert!(!should_drop_non_keyframe_while_awaiting_idr(
            &mut awaiting,
            true,
            t0 + Duration::from_millis(35)
        ));
        assert!(awaiting.is_none());

        // 后续普通 P 帧恢复正常放行
        assert!(!should_drop_non_keyframe_while_awaiting_idr(
            &mut awaiting,
            false,
            t0 + Duration::from_millis(45)
        ));

        // 极端兜底：若驱动未标记关键帧超过 1s 保护窗口，自动放行防永久断流
        awaiting = Some(t0);
        assert!(!should_drop_non_keyframe_while_awaiting_idr(
            &mut awaiting,
            false,
            t0 + AWAITING_IDR_MAX_DROP_WINDOW
        ));
        assert!(awaiting.is_none());
    }
}
