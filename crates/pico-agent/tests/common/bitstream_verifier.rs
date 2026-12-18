#![allow(dead_code)]

use std::io::Write;
use std::process::{Command, Stdio};

use pico_agent::video_encoder::{EncodedVideoPacket, VideoCodecProfile};

pub const fn codec_ffmpeg_demuxer_name(codec: VideoCodecProfile) -> &'static str {
    match codec {
        VideoCodecProfile::H264 => "h264",
        VideoCodecProfile::Hevc8Bit | VideoCodecProfile::Hevc10Bit => "hevc",
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BitstreamVerifyError {
    #[error("no encoded bitstream packets in receiver")]
    EmptyBitstream,

    #[error("ffmpeg executable not found on host")]
    FfmpegUnavailable,

    #[error("ffmpeg execution failed: {0}")]
    FfmpegFailed(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug)]
pub struct DecodedRgbFrame {
    pub width: u32,
    pub height: u32,
    /// 按行主序存储的 8-bit `RGB24` 像素（长度 = `width * height * 3`）。
    pub rgb24: Vec<u8>,
}

impl DecodedRgbFrame {
    /// 计算指定归一化矩形区域 `[x0..x1, y0..y1]` 内的平均 `(R, G, B)` 值（0.0..=255.0）。
    pub fn region_mean_rgb(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> [f64; 3] {
        let sx = x0.min(self.width);
        let ex = x1.min(self.width);
        let sy = y0.min(self.height);
        let ey = y1.min(self.height);
        let mut sum = [0u64; 3];
        let mut count = 0u64;
        for y in sy..ey {
            let row_off = (y as usize) * (self.width as usize) * 3;
            for x in sx..ex {
                let off = row_off + (x as usize) * 3;
                sum[0] += u64::from(self.rgb24[off]);
                sum[1] += u64::from(self.rgb24[off + 1]);
                sum[2] += u64::from(self.rgb24[off + 2]);
                count += 1;
            }
        }
        if count == 0 {
            return [0.0; 3];
        }
        [
            sum[0] as f64 / count as f64,
            sum[1] as f64 / count as f64,
            sum[2] as f64 / count as f64,
        ]
    }
}

#[derive(Clone, Debug)]
pub struct DecodedStreamVerification {
    pub codec: VideoCodecProfile,
    pub decoded_width: u32,
    pub decoded_height: u32,
    pub decoded_pix_fmt: String,
    /// 从 ffmpeg 解码流信息解析的色彩范围标识（如 `"pc"` 表示 Full Range、`"tv"` 表示 Limited Range）。
    pub decoded_color_range: String,
    /// ffmpeg 原始 stderr 日志（用于断言是否存在码流解码错误/告警）。
    pub ffmpeg_stderr: String,
    pub frames: Vec<DecodedRgbFrame>,
}

/// 本地码流核验接收器：收集编码包、关键帧标志、帧计数与时间戳，支持交由本机 `ffmpeg` 解码逐帧核验。
#[derive(Clone, Debug, Default)]
pub struct LocalBitstreamVerifierSink {
    packets: Vec<EncodedVideoPacket>,
}

impl LocalBitstreamVerifierSink {
    pub fn new() -> Self {
        Self {
            packets: Vec::new(),
        }
    }

    pub fn push(&mut self, packet: EncodedVideoPacket) {
        self.packets.push(packet);
    }

    pub fn packets(&self) -> &[EncodedVideoPacket] {
        &self.packets
    }

    pub fn packet_count(&self) -> usize {
        self.packets.len()
    }

    pub fn keyframe_count(&self) -> usize {
        self.packets.iter().filter(|p| p.is_keyframe).count()
    }

    pub fn total_bytes(&self) -> usize {
        self.packets.iter().map(|p| p.annex_b_data.len()).sum()
    }

    pub fn clear(&mut self) {
        self.packets.clear();
    }

    pub fn concatenated_annex_b(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total_bytes());
        for p in &self.packets {
            out.extend_from_slice(&p.annex_b_data);
        }
        out
    }

    pub fn ffmpeg_available() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// 将当前接收器内全部同编码/同分辨率码流交由本机 `ffmpeg` 解码并探测分辨率、像素格式与逐帧 RGB24 像素。
    pub fn verify_with_ffmpeg(&self) -> Result<DecodedStreamVerification, BitstreamVerifyError> {
        let first = self
            .packets
            .first()
            .ok_or(BitstreamVerifyError::EmptyBitstream)?;
        if !Self::ffmpeg_available() {
            return Err(BitstreamVerifyError::FfmpegUnavailable);
        }
        let codec = first.codec;
        let expected_w = first.width;
        let expected_h = first.height;
        let raw_stream = self.concatenated_annex_b();

        let mut probed_pix_fmt = String::new();
        let mut probed_color_range = String::new();
        let mut probed_w = expected_w;
        let mut probed_h = expected_h;

        let mut child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "info",
                "-f",
                codec_ffmpeg_demuxer_name(codec),
                "-i",
                "pipe:0",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdin_writer = child.stdin.take().map(|mut stdin| {
            std::thread::spawn(move || {
                let _ = stdin.write_all(&raw_stream);
            })
        });
        let output = child.wait_with_output()?;
        if let Some(handle) = stdin_writer {
            let _ = handle.join();
        }
        let stderr_text = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return Err(BitstreamVerifyError::FfmpegFailed(format!(
                "exit={} stderr={stderr_text}",
                output.status
            )));
        }

        for line in stderr_text.lines() {
            if line.contains("Stream #0:0") && line.contains("Video:") {
                for token in line.split(',') {
                    let t = token.trim();
                    if probed_pix_fmt.is_empty()
                        && (t.starts_with("yuv420p")
                            || t.starts_with("yuvj420p")
                            || t.starts_with("nv12")
                            || t.starts_with("p010"))
                    {
                        probed_pix_fmt = t.split(['(', ' ']).next().unwrap_or(t).to_owned();
                        if let Some((_, inside)) = t.split_once('(') {
                            let range_tok = inside
                                .split([')', ',', '/', ' '])
                                .next()
                                .unwrap_or("")
                                .trim();
                            if matches!(range_tok, "pc" | "tv") {
                                probed_color_range = range_tok.to_owned();
                            }
                        } else if t.starts_with("yuvj420p") {
                            probed_color_range = "pc".to_owned();
                        }
                    }
                    if let Some((w_str, h_rest)) = t.split_once('x')
                        && let Ok(w) = w_str.trim().parse::<u32>()
                        && let Some(h_str) = h_rest.split_whitespace().next()
                        && let Ok(h) = h_str.parse::<u32>()
                        && w >= 16
                        && h >= 16
                    {
                        probed_w = w;
                        probed_h = h;
                    }
                }
            }
        }

        let frame_bytes = (probed_w as usize) * (probed_h as usize) * 3;
        if frame_bytes == 0 || output.stdout.len() < frame_bytes {
            return Err(BitstreamVerifyError::FfmpegFailed(format!(
                "decoded output byte count insufficient: got={}, expected_per_frame={frame_bytes}, stderr={stderr_text}",
                output.stdout.len()
            )));
        }
        let frame_count = output.stdout.len() / frame_bytes;
        let mut frames = Vec::with_capacity(frame_count);
        for idx in 0..frame_count {
            let start = idx * frame_bytes;
            frames.push(DecodedRgbFrame {
                width: probed_w,
                height: probed_h,
                rgb24: output.stdout[start..start + frame_bytes].to_vec(),
            });
        }

        Ok(DecodedStreamVerification {
            codec,
            decoded_width: probed_w,
            decoded_height: probed_h,
            decoded_pix_fmt: probed_pix_fmt,
            decoded_color_range: probed_color_range,
            ffmpeg_stderr: stderr_text.into_owned(),
            frames,
        })
    }
}
