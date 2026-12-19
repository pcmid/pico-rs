//! 通用硬件视频编码抽象 `VideoEncoderBackend` 与 `VulkanVideoBackend` 跨厂商主后端。
//!
//! 严格跨显卡通用：所有队列族、编码 Profile、DPB 槽位布局、CTB/TB 块尺寸与码率控制模式均经
//! `VK_KHR_video_queue` / `VK_KHR_video_encode_queue` / `VK_KHR_video_encode_h264` / `VK_KHR_video_encode_h265`
//! 在运行时动态查询，零显卡型号硬编码。

mod backend;
mod codec_params;
mod codec_record;
mod encode;
mod images;
mod session;
mod types;

const LOG_TARGET: &str = module_path!();

pub use backend::{VulkanVideoBackend, compute_constant_qp_for_bitrate};
pub use types::{
    DirectStorageProbeInfo, EncodedVideoPacket, InFlightVideoEncode, VideoCodecProfile,
    VideoEncoderBackend, VideoEncoderConfig, VideoEncoderError,
};

#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use ash::vk;

#[cfg(test)]
use self::images::resolve_direct_storage_image_plan;
#[cfg(test)]
use crate::gpu_vulkan::VulkanGpuContext;
#[cfg(test)]
use crate::preprocess::{PreprocessOutputFormat, VideoColorRange};

#[cfg(test)]
#[path = "../tests/common/bitstream_verifier.rs"]
pub(crate) mod bitstream_verifier;

#[cfg(test)]
mod tests;
