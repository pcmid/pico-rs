use std::time::Duration;

use ash::vk;
use pico_ipc::time::MonotonicNs;

use super::source::DesktopCaptureSource;
use super::types::{
    CapturedDesktopFrame, CapturedFrameBacking, DamageRect, DesktopCaptureError, DesktopCaptureTier,
};
use crate::preprocess::{
    FramePreprocessPass, PreprocessError, PreprocessInputSource, PreprocessSourceRect,
    PreprocessTextureViewDesc,
};
use crate::video_encoder::{EncodedVideoPacket, VideoEncoderBackend, VideoEncoderError};

// =============================================================================
// 物理屏无损串流切分辨率管线：`DesktopStreamPipeline`
// =============================================================================

#[derive(Debug, thiserror::Error)]
pub enum DesktopStreamError {
    #[error("desktop capture error: {0}")]
    Capture(#[from] DesktopCaptureError),

    #[error("GPU preprocess error: {0}")]
    Preprocess(#[from] PreprocessError),

    #[error("video encoder error: {0}")]
    Encode(#[from] VideoEncoderError),
}

/// 桌面采集 → GPU 预处理缩放/转码 → 硬件编码一体化管线。
///
/// 物理屏收到 `SetDisplayResolutionRequest` 时，仅调用 [`Self::reconfigure_stream_resolution`]
/// 热更新预处理输出分辨率与编码器分辨率，绝对不触碰宿主机物理显示模式。
pub struct DesktopStreamPipeline {
    capture: DesktopCaptureSource,
    preprocess: FramePreprocessPass,
    encoder: Box<dyn VideoEncoderBackend>,
}

impl DesktopStreamPipeline {
    pub fn new(
        capture: DesktopCaptureSource,
        preprocess: FramePreprocessPass,
        encoder: Box<dyn VideoEncoderBackend>,
    ) -> Self {
        Self {
            capture,
            preprocess,
            encoder,
        }
    }

    pub const fn capture_tier(&self) -> DesktopCaptureTier {
        self.capture.tier()
    }

    pub fn stream_resolution(&self) -> (u32, u32) {
        let cfg = self.encoder.config();
        (cfg.width, cfg.height)
    }

    /// 无损串流切分辨率：仅热更新 GPU 预处理缩放目标与硬件编码器输出分辨率，绝不修改物理显示器模式。
    pub fn reconfigure_stream_resolution(
        &mut self,
        target_width: u32,
        target_height: u32,
    ) -> Result<(), DesktopStreamError> {
        let fps = self.encoder.config().fps;
        let fmt = self.encoder.config().codec.required_input_format();
        self.preprocess
            .reconfigure(target_width, target_height, fmt)?;
        self.encoder.reconfigure(target_width, target_height, fps)?;
        Ok(())
    }

    pub fn request_idr(&mut self) {
        self.encoder.request_idr();
    }

    pub fn update_bitrate(&mut self, bitrate_bps: u64) -> Result<(), DesktopStreamError> {
        self.encoder.update_bitrate(bitrate_bps)?;
        Ok(())
    }

    /// 捕获一帧桌面画面并经 `FramePreprocessPass` + `VideoEncoderBackend` 零拷贝缩放硬编。
    ///
    /// - 预处理 GPU 读取源图像完成后立刻通过回调归还抓屏缓冲槽位为 `Free`；
    /// - 若超时未产生新画面则返回 `Ok(None)`。
    pub fn capture_and_encode_next(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(CapturedDesktopFrameMeta, EncodedVideoPacket)>, DesktopStreamError> {
        let Some(frame) = self.capture.capture_next_frame(timeout)? else {
            return Ok(None);
        };
        let meta = CapturedDesktopFrameMeta {
            tier: frame.tier,
            source_width: frame.width,
            source_height: frame.height,
            timestamp_ns: frame.timestamp_ns,
            damage_rects: frame.damage_rects.clone(),
            zero_copy: frame.is_zero_copy(),
        };
        let packet = self.encode_captured_frame(frame)?;
        Ok(Some((meta, packet)))
    }

    /// 将单帧 `CapturedDesktopFrame` 经 GPU 信号量直连预处理与硬件视频编码器，编码完成立刻归还上游槽位。
    pub fn encode_captured_frame(
        &mut self,
        frame: CapturedDesktopFrame,
    ) -> Result<EncodedVideoPacket, DesktopStreamError> {
        let pts_ns = frame.timestamp_ns.as_ns();
        let copy_target = self.encoder.prepare_input_target();
        let mut _uploaded_keepalive = None;

        let mut pending = match &frame.backing {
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
                self.preprocess
                    .submit_frame_async(&input, None, None, Some(copy_target))?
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
                self.preprocess
                    .submit_frame_async(&input, None, None, Some(copy_target))?
            }
            CapturedFrameBacking::CpuPixels {
                pixels,
                stride_bytes,
                vk_format,
                swap_rb,
                flip_y,
            } => {
                let uploaded = self.preprocess.upload_cpu_pixels(
                    pixels,
                    frame.width,
                    frame.height,
                    *stride_bytes,
                    *vk_format,
                )?;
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
                let p =
                    self.preprocess
                        .submit_frame_async(&input, None, None, Some(copy_target))?;
                _uploaded_keepalive = Some(uploaded);
                p
            }
        };

        let pkt_res = self.encoder.encode_prepared_frame(pts_ns);
        if pkt_res.is_ok() {
            pending.mark_gpu_completed();
        }
        drop(pending);
        drop(_uploaded_keepalive);
        drop(frame);
        Ok(pkt_res?)
    }

    pub fn encoder_mut(&mut self) -> &mut dyn VideoEncoderBackend {
        self.encoder.as_mut()
    }
}

/// 采集帧元数据摘要（供诊断与端到端测试断言）。
#[derive(Clone, Debug)]
pub struct CapturedDesktopFrameMeta {
    pub tier: DesktopCaptureTier,
    pub source_width: u32,
    pub source_height: u32,
    pub timestamp_ns: MonotonicNs,
    pub damage_rects: Vec<DamageRect>,
    pub zero_copy: bool,
}
