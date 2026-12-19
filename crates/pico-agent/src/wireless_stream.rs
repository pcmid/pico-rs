//! 阶段 2 无线桌面出画与 VR 双目独立通道出画 GPU 编码推流管线。
//!
//! - 严格在已授权的 [`MediaSessionGate`] 世代内运行，任何一帧推流前二次校验世代有效；
//! - 桌面出画：接入 `DesktopCaptureSource` + `FramePreprocessPass`（高度 64 像素向上对齐 + 底部黑边填充，
//!   绝不修改物理显示模式）+ `VulkanVideoBackend`（HEVC 8-bit 无限 GOP，按需 `0xbd 0x01` IDR 不归零 `frame_index`）；
//! - VR 双目出画：消费 `SubmittedOpenXrFrame`，GPU 等待 `SYNC_FD` 后按左右眼独立经
//!   `FramePreprocessPass` + `VulkanVideoBackend` 编码，分别经头显协商的左眼（典型 `Ch 0x05`）与右眼（典型 `Ch 0x07`）
//!   封装 60B 混合端序包头（渲染旋转 `-q`、位置、逐眼注视中心与头显 `CLOCK_MONOTONIC` 纳秒）推送，
//!   左右眼各自独立支持 `0xbd 0x01` 按需 IDR。

mod config;
mod desktop_worker;
mod helpers;
mod vr_idle;
mod vr_loop;
mod vr_worker;

const LOG_TARGET: &str = module_path!();

pub use config::{
    CompletedOpenXrConsume, DesktopFrameProvider, DesktopFrameProviderFactory,
    DesktopWorkerCaptureSource, ET_AADT_HIGH_RES_THRESHOLD, VrEncodeScalingMode,
    VrStereoEncodeConfig, WirelessStreamTelemetryUpdate, codec_profile_display_name,
    codec_profile_to_wire_kind, codec_profile_wire_name, resolve_codec_profile_with_capabilities,
    resolve_supported_codec_profile, resolve_supported_codec_profile_for_host,
};
pub use desktop_worker::{DesktopStreamWorkerParams, DesktopWirelessWorker};
pub(crate) use helpers::extract_vr_render_pose;
pub use vr_worker::{VrStereoWirelessWorker, VrStereoWorkerParams};

#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::{Duration, Instant};

#[cfg(test)]
use ash::vk;
#[cfg(test)]
use bytes::Bytes;
#[cfg(test)]
use pico_ipc::time::MonotonicNs;
#[cfg(test)]
use pico_protocol::media::VideoFrameHeader;
#[cfg(test)]
use tokio::sync::{mpsc, watch};

#[cfg(test)]
use self::helpers::{
    AWAITING_IDR_MAX_DROP_WINDOW, MuxSendOutcome, duplicate_right_eye_sync_fd_with,
    encode_desktop_mux_or_request_idr, encode_vr_pair_mux_or_request_idr,
    mark_vr_dropped_after_left_finish, send_media_item_interruptible,
    should_drop_non_keyframe_while_awaiting_idr, unwrap_vr_encoded_pair_or_request_idr,
};
#[cfg(test)]
use self::vr_worker::{VrFrameQueue, emit_completed_openxr_consume};
#[cfg(test)]
use crate::gpu_vulkan::VulkanGpuContext;
#[cfg(test)]
use crate::media_gate::MediaSessionGate;
#[cfg(test)]
use crate::openxr_ipc::SubmittedOpenXrFrame;
#[cfg(test)]
use crate::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessOutputFormat, PreprocessSourceRect,
    PreprocessTextureViewDesc,
};
#[cfg(test)]
use crate::protocol_session::{MediaOutboundItem, SendQueueMetrics};
#[cfg(test)]
use crate::tracking_ingest::VrRenderPoseSnapshot;
#[cfg(test)]
use crate::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};

#[cfg(test)]
mod tests;
