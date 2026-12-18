//! 4K60 流水线并行化、Vulkan Video 低延迟编码、Full Range 色彩还原、
//! 多线程 Tokio 非阻塞回收与帧率/Wi-Fi 遥测专项验证。
//!
//! 隔离红线：
//! - 仅使用 `tempfile::tempdir()` 与 `127.0.0.1:0` 临时端口；
//! - 绝不触碰宿主机活进程、`/run/user/1000/pico-rs`、`~/.config` 或物理显示模式。

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ash::vk;
use bytes::BytesMut;
use pico_agent::abr::AbrSignalSample;
use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioError, AudioIoBackend, DownlinkCaptureMode, PcmFrame10ms,
};
use pico_agent::capabilities::{
    PHYSICAL_DESKTOP_MAX_STREAM_FPS, PhysicalDisplayInfo, PhysicalDisplayMode,
    VIRTUAL_DESKTOP_MAX_STREAM_FPS, clamp_desktop_stream_fps,
};
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::connection_slot::parse_hmd_link_telemetry;
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::desktop_capture::{
    CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureConfig, DesktopCaptureSource,
    DesktopCaptureTier,
};
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessOutputFormat, PreprocessSourceRect,
    PreprocessTextureViewDesc, UploadedCpuImage, VideoColorRange,
};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use pico_agent::wireless_stream::{
    DesktopFrameProvider, DesktopStreamWorkerParams, DesktopWirelessWorker,
    WirelessStreamTelemetryUpdate,
};
use pico_ipc::control::{
    ActiveStreamingMode, AudioOutputMode, ControlClientMessage, ControlCommand, ControlHandshake,
    ControlServerMessage, DaemonStateView, DiagnosticLogLevel, HostCapabilities,
    VideoCodecCapability, VideoEncoderBackendKind, encode_control_frame, try_decode_control_frame,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_connect_peer_service_request, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{NormalizedClipboard, RawClipboardCandidate};
use pico_protocol::config::{HostConnectPolicy, StreamingSettings, VerificationMode};
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, Prc1Preamble, try_decode_mux_frame,
};
use pico_protocol::media::{
    align_hevc_height_64, compute_desktop_bitrate_kbps, split_video_frame_payload,
};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, AudioCodecParam, AudioTrack,
    ChangeDisplayStreamingParamRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, ControlTrack, DEFAULT_APP_VERSION_CODE, DEFAULT_APP_VERSION_NAME,
    DEFAULT_SERVICE_VERSION, DEFAULT_SESSION_NAME, DEFAULT_STREAM_FRAMING_MODE,
    DesktopStreamingHmdEvent, DeviceInfo, DisplayResolution, DisplayStreamingParam,
    PicoConnectAppInfo, ServiceInfo, ServiceType, SessionActionType, SessionParam,
    SetStreamingSessionParamResponse, StartDisplayStreamingRequest, StreamFramingParam,
    TrackDirection, TransportParam, UpdateDesktopStreamingStatisticsEvent, VideoTrack,
};
use pico_protocol::tracking::{SessionControlEvent, decode_session_control_event};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::{mpsc, oneshot};

#[path = "common/bitstream_verifier.rs"]
mod bitstream_verifier;
#[path = "common/in_memory_vdisp.rs"]
mod in_memory_vdisp;
use bitstream_verifier::LocalBitstreamVerifierSink;

static PERF_GPU_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Default)]
struct NullAudioBackend;
impl AudioIoBackend for NullAudioBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn stop_streams(&mut self) {}
}

#[derive(Debug, Default)]
struct NullClipboardBackend;
impl ClipboardBackend for NullClipboardBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        Ok(Vec::new())
    }
    fn write_normalized(&self, _payload: &NormalizedClipboard) -> Result<(), ClipboardError> {
        Ok(())
    }
}

#[derive(Debug, Default)]
struct NullTrayBackend;
impl TrayBackend for NullTrayBackend {
    fn is_host_registered(&self) -> bool {
        false
    }
    fn update_menu(&mut self, _snapshot: &TrayMenuSnapshot) {}
}

/// 生成每帧剧烈变化的 4K 动态测试图（移动色块 + 对角渐变 + 高频条纹，杜绝静态帧作弊）。
fn build_dynamic_4k_rgba(width: u32, height: u32, frame_idx: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut out = vec![0u8; w * h * 4];
    let shift_x = ((frame_idx as usize) * 53) % w;
    let shift_y = ((frame_idx as usize) * 37) % h;
    let block_x = ((frame_idx as usize) * 97) % w.saturating_sub(640).max(1);
    let block_y = ((frame_idx as usize) * 71) % h.saturating_sub(480).max(1);
    let phase = (frame_idx.wrapping_mul(19) & 0xFF) as u8;

    for y in 0..h {
        let row = &mut out[y * w * 4..(y + 1) * w * 4];
        let in_block_y = y >= block_y && y < block_y + 480;
        let gy = (((y + shift_y) * 255) / h) as u8;
        let stripe_y = ((y + shift_y) >> 3) & 1;
        for x in 0..w {
            let off = x * 4;
            if in_block_y && x >= block_x && x < block_x + 640 {
                // 高对比度移动前景块 + 高频棋盘纹理
                let checker = (((x + shift_x) >> 2) ^ stripe_y) & 1;
                if checker == 0 {
                    row[off] = 245u8.wrapping_sub(phase >> 1);
                    row[off + 1] = 32u8.wrapping_add(phase >> 2);
                    row[off + 2] = 220u8.wrapping_sub(phase >> 2);
                } else {
                    row[off] = 20u8.wrapping_add(phase >> 2);
                    row[off + 1] = 235u8.wrapping_sub(phase >> 2);
                    row[off + 2] = 40u8.wrapping_add(phase >> 1);
                }
                row[off + 3] = 255;
            } else {
                // 连续滚动彩虹渐变 + 高频细条纹
                let gx = (((x + shift_x) * 255) / w) as u8;
                let fine = if ((x + y + shift_x) & 7) == 0 {
                    48u8
                } else {
                    0u8
                };
                row[off] = gx.wrapping_add(phase).saturating_add(fine);
                row[off + 1] = gy.wrapping_sub(phase >> 1);
                row[off + 2] = (gx ^ gy).wrapping_add(fine);
                row[off + 3] = 255;
            }
        }
    }
    out
}

/// 生成 6 块纯色校准图（黑 / 白 / 中灰 / 红 / 绿 / 蓝），用于严格核验 Full Range 与 Limited Range 色彩还原。
/// 布局：上排 3 块 `[黑(0,0,0), 白(255,255,255), 中灰(128,128,128)]`，下排 3 块 `[红(255,0,0), 绿(0,255,0), 蓝(0,0,255)]`。
fn build_six_patch_color_chart_rgba(width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let bottom = y >= h / 2;
        for x in 0..w {
            let col = (x * 3) / w;
            let rgb = match (bottom, col) {
                (false, 0) => [0u8, 0, 0],
                (false, 1) => [255, 255, 255],
                (false, _) => [128, 128, 128],
                (true, 0) => [255, 0, 0],
                (true, 1) => [0, 255, 0],
                (true, _) => [0, 0, 255],
            };
            let off = (y * w + x) * 4;
            out[off] = rgb[0];
            out[off + 1] = rgb[1];
            out[off + 2] = rgb[2];
            out[off + 3] = 255;
        }
    }
    out
}

fn ffprobe_color_range(annex_b: &[u8], demuxer: &str) -> Option<String> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-f",
            demuxer,
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=color_range,color_space,color_primaries,color_transfer",
            "-of",
            "default=noprint_wrappers=1",
            "pipe:0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let bytes = annex_b.to_vec();
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            use std::io::Write as _;
            let _ = stdin.write_all(&bytes);
        })
    });
    let output = child.wait_with_output().ok()?;
    if let Some(h) = writer {
        let _ = h.join();
    }
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(val) = line.strip_prefix("color_range=") {
            return Some(val.trim().to_owned());
        }
    }
    None
}

fn percentile_ms(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn assert_rgb_close(actual: [f64; 3], expected: [f64; 3], max_err: f64, label: &str) {
    for (ch, name) in [(0usize, "R"), (1, "G"), (2, "B")] {
        let diff = (actual[ch] - expected[ch]).abs();
        assert!(
            diff <= max_err,
            "[{label}] {name} 通道偏差超限: actual={actual:.2?}, expected={expected:.2?}, diff={diff:.2} > {max_err}"
        );
    }
}

// =============================================================================
// 测试 1：真实 GPU 桌面 HEVC Full Range（video_full_range_flag=1 + BT.709 Full Range）
// 与 VR Limited Range 解码色彩精度对比验证（含 64px 高度对齐底部黑边验证）
// =============================================================================

#[test]
fn real_gpu_desktop_hevc_full_range_and_vr_limited_range_color_accuracy() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() || !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 Vulkan Video HEVC 或 ffmpeg");
        return;
    }

    // 使用 640x360 可见尺寸 -> 640x384（64px 对齐），同时验证 Full Range 与底部对齐黑边填充。
    let vis_w = 640u32;
    let vis_h = 360u32;
    let coded_h = align_hevc_height_64(vis_h);
    assert_eq!(coded_h, 384);

    let chart = build_six_patch_color_chart_rgba(vis_w, vis_h);

    for (range, expected_tag, label) in [
        (VideoColorRange::Full, "pc", "Desktop-HEVC-FullRange"),
        (VideoColorRange::Limited, "tv", "VR-HEVC-LimitedRange"),
    ] {
        let cfg =
            VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, vis_w, coded_h, 60, 12_000_000)
                .with_color_range(range);
        let mut encoder = VulkanVideoBackend::new(Arc::clone(&ctx), cfg)
            .unwrap_or_else(|e| panic!("[{label}] 创建编码器失败: {e}"));
        let mut preprocess = FramePreprocessPass::new(
            Arc::clone(&ctx),
            vis_w,
            coded_h,
            PreprocessOutputFormat::Nv12,
        )
        .unwrap_or_else(|e| panic!("[{label}] 创建预处理管线失败: {e}"));
        preprocess.set_color_range(range);

        let uploaded = preprocess
            .upload_cpu_pixels(&chart, vis_w, vis_h, vis_w * 4, vk::Format::R8G8B8A8_UNORM)
            .expect("上传校准图失败");
        let mut sink = LocalBitstreamVerifierSink::new();

        for i in 0..4u32 {
            let copy_target = encoder.prepare_input_target();
            let mut pending = preprocess
                .submit_frame_async(
                    &PreprocessInputSource::Single {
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
                    },
                    Some((vis_w, vis_h)),
                    None,
                    Some(copy_target),
                )
                .unwrap_or_else(|e| panic!("[{label}] 异步预处理提交失败: {e}"));
            let pkt = encoder
                .encode_prepared_frame(i64::from(i) * 16_666_667)
                .unwrap_or_else(|e| panic!("[{label}] 编码失败: {e}"));
            pending.mark_gpu_completed();
            drop(pending);
            sink.push(pkt);
        }

        let annex_b = sink.concatenated_annex_b();
        if let Some(probed_range) = ffprobe_color_range(&annex_b, "hevc") {
            assert_eq!(
                probed_range, expected_tag,
                "[{label}] ffprobe 探测到 VUI color_range={probed_range}，预期 {expected_tag}"
            );
        }

        let decoded = sink
            .verify_with_ffmpeg()
            .unwrap_or_else(|e| panic!("[{label}] ffmpeg 解码失败: {e}"));
        assert_eq!(decoded.decoded_color_range, expected_tag);
        assert_eq!(decoded.decoded_width, vis_w);
        assert_eq!(decoded.decoded_height, coded_h);
        assert_eq!(decoded.frames.len(), 4);
        assert!(
            !decoded.ffmpeg_stderr.contains("[hevc @"),
            "[{label}] ffmpeg 解码产生 HEVC 告警/错误: {}",
            decoded.ffmpeg_stderr
        );

        // 核验 IDR (f0) 与 P 帧 (f3) 的 6 块颜色还原精度 + 底部 24px 对齐填充黑边
        for (fi, frame_label) in [(0usize, "f0-IDR"), (3usize, "f3-P")] {
            let f = &decoded.frames[fi];
            let black = f.region_mean_rgb(30, 30, 180, 150);
            let white = f.region_mean_rgb(240, 30, 390, 150);
            let gray = f.region_mean_rgb(460, 30, 610, 150);
            let red = f.region_mean_rgb(30, 210, 180, 330);
            let green = f.region_mean_rgb(240, 210, 390, 330);
            let blue = f.region_mean_rgb(460, 210, 610, 330);
            let pad_black = f.region_mean_rgb(32, vis_h + 4, vis_w - 32, coded_h - 4);

            eprintln!(
                "[{label}-{frame_label}] range={} black={black:.2?} white={white:.2?} gray={gray:.2?} red={red:.2?} green={green:.2?} blue={blue:.2?} pad={pad_black:.2?}",
                decoded.decoded_color_range
            );

            // 严格精度断言（黑 <= 3，白 >= 252，中灰 <= 5，三原色 <= 8，对齐黑边 <= 3）
            assert_rgb_close(
                black,
                [0.0, 0.0, 0.0],
                3.0,
                &format!("{label}-{frame_label}-black"),
            );
            assert_rgb_close(
                white,
                [255.0, 255.0, 255.0],
                3.0,
                &format!("{label}-{frame_label}-white"),
            );
            assert_rgb_close(
                gray,
                [128.0, 128.0, 128.0],
                5.0,
                &format!("{label}-{frame_label}-gray"),
            );
            assert_rgb_close(
                red,
                [255.0, 0.0, 0.0],
                8.0,
                &format!("{label}-{frame_label}-red"),
            );
            assert_rgb_close(
                green,
                [0.0, 255.0, 0.0],
                8.0,
                &format!("{label}-{frame_label}-green"),
            );
            assert_rgb_close(
                blue,
                [0.0, 0.0, 255.0],
                8.0,
                &format!("{label}-{frame_label}-blue"),
            );
            assert_rgb_close(
                pad_black,
                [0.0, 0.0, 0.0],
                3.0,
                &format!("{label}-{frame_label}-align64-pad"),
            );
        }
    }
}

// =============================================================================
// 测试 2：本机真实 GPU 4K60（3840x2160 -> 3840x2176, 81,920 kbps）连续动态变化画面压测
// + 端到端 DesktopWirelessWorker 持续推流实际帧率验证（绝不锁死 40.0 fps）
// + 只读 Wayland ext-image-copy-capture-v1 3 槽并行采集+编码实测
// =============================================================================

#[test]
fn real_gpu_4k60_dynamic_hevc_full_range_latency_and_throughput_benchmark() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] 当前 GPU 不支持 Vulkan Video HEVC");
        return;
    }

    let vis_w = 3840u32;
    let vis_h = 2160u32;
    let coded_h = align_hevc_height_64(vis_h);
    assert_eq!(coded_h, 2176);
    let bitrate_kbps = compute_desktop_bitrate_kbps(vis_w, vis_h, 60);
    assert_eq!(bitrate_kbps, 81_920);

    let mut cfg = VideoEncoderConfig::new(
        VideoCodecProfile::Hevc8Bit,
        vis_w,
        coded_h,
        60,
        u64::from(bitrate_kbps) * 1_000,
    )
    .with_color_range(VideoColorRange::Full);
    cfg.gop_size = 0; // 与桌面无线推流无限 GOP 一致

    let mut encoder =
        VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("创建 4K HEVC 编码器失败");
    let mut preprocess = FramePreprocessPass::new(
        Arc::clone(&ctx),
        vis_w,
        coded_h,
        PreprocessOutputFormat::Nv12,
    )
    .expect("创建 4K 预处理管线失败");
    preprocess.set_color_range(VideoColorRange::Full);

    let probe = encoder.direct_storage_probe_info();
    eprintln!(
        "[4K60-bench] encoder_probe: coded={}x{} bitrate={}kbps tuning={:?} quality_level={:?} direct_storage_write={} rc_mode={:?} base_create={:?} base_usage={:?} probe_ok={} probed_create={:?} probed_usage={:?} selected_create={:?}",
        vis_w,
        coded_h,
        bitrate_kbps,
        encoder.active_tuning_mode(),
        encoder.active_quality_level(),
        encoder.direct_storage_write_enabled(),
        encoder.active_rate_control_mode(),
        probe.base_create_flags,
        probe.base_usage_flags,
        probe.probe_query_succeeded,
        probe.probed_create_flags,
        probe.probed_usage_flags,
        probe.selected_create_flags,
    );

    // 预生成 6 张互不相同的 4K 动态纹理驻留显存，模拟零拷贝 DMA-BUF 每帧变化画面
    const RING_LEN: usize = 6;
    let mut gpu_ring: Vec<UploadedCpuImage> = Vec::with_capacity(RING_LEN);
    for idx in 0..RING_LEN {
        let rgba = build_dynamic_4k_rgba(vis_w, vis_h, idx as u32);
        let uploaded = preprocess
            .upload_cpu_pixels(&rgba, vis_w, vis_h, vis_w * 4, vk::Format::R8G8B8A8_UNORM)
            .expect("预上传 4K 动态纹理失败");
        gpu_ring.push(uploaded);
    }

    // 预热 6 帧（避开冷启动时钟爬坡）
    for i in 0..6u32 {
        let src = &gpu_ring[(i as usize) % RING_LEN];
        let copy_target = encoder.prepare_input_target();
        let mut pending = preprocess
            .submit_frame_async(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: src.image,
                        cached_view: Some(src.view),
                        format: src.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                Some((vis_w, vis_h)),
                None,
                Some(copy_target),
            )
            .expect("预热提交失败");
        let _ = encoder
            .encode_prepared_frame(i64::from(i) * 16_666_667)
            .expect("预热编码失败");
        pending.mark_gpu_completed();
    }

    // 连续压测 120 帧（2 秒 4K60 动态变化画面）
    const BENCH_FRAMES: usize = 120;
    let mut frame_ms = Vec::with_capacity(BENCH_FRAMES);
    let mut pre_sub_sum = 0.0f64;
    let mut enc_sub_sum = 0.0f64;
    let mut enc_fin_sum = 0.0f64;
    let mut bytes_sum = 0usize;
    let mut verifier_sink = LocalBitstreamVerifierSink::new();
    encoder.request_idr();
    let total_start = Instant::now();
    for i in 0..BENCH_FRAMES {
        let src = &gpu_ring[i % RING_LEN];
        let t0 = Instant::now();
        let copy_target = encoder.prepare_input_target();
        let mut pending = preprocess
            .submit_frame_async(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: src.image,
                        cached_view: Some(src.view),
                        format: src.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                Some((vis_w, vis_h)),
                None,
                Some(copy_target),
            )
            .expect("4K 动态帧预处理失败");
        let t1 = Instant::now();
        let in_flight = encoder
            .submit_prepared_frame(((i + 6) as i64) * 16_666_667)
            .expect("4K 动态帧编码提交失败");
        let t2 = Instant::now();
        let pkt = encoder
            .finish_submitted_frame(in_flight)
            .expect("4K 动态帧编码回收失败");
        let t3 = Instant::now();
        pending.mark_gpu_completed();
        drop(pending);
        pre_sub_sum += t1.duration_since(t0).as_secs_f64() * 1000.0;
        enc_sub_sum += t2.duration_since(t1).as_secs_f64() * 1000.0;
        enc_fin_sum += t3.duration_since(t2).as_secs_f64() * 1000.0;
        bytes_sum += pkt.annex_b_data.len();
        frame_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        if i < 8 {
            verifier_sink.push(pkt);
        }
    }
    let total_elapsed = total_start.elapsed();
    let max_achievable_fps = (BENCH_FRAMES as f64) / total_elapsed.as_secs_f64();

    let mut sorted = frame_ms.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let avg_ms = frame_ms.iter().sum::<f64>() / (frame_ms.len() as f64);
    let p50_ms = percentile_ms(&sorted, 0.50);
    let p95_ms = percentile_ms(&sorted, 0.95);
    let p99_ms = percentile_ms(&sorted, 0.99);

    eprintln!(
        "[4K60-bench] 120 dynamic frames: avg={avg_ms:.2}ms (pre_sub={:.2}ms enc_sub={:.2}ms enc_fin={:.2}ms avg_bytes={}) P50={p50_ms:.2}ms P95={p95_ms:.2}ms P99={p99_ms:.2}ms max_fps={max_achievable_fps:.1} total={:.1}ms",
        pre_sub_sum / (BENCH_FRAMES as f64),
        enc_sub_sum / (BENCH_FRAMES as f64),
        enc_fin_sum / (BENCH_FRAMES as f64),
        bytes_sum / BENCH_FRAMES,
        total_elapsed.as_secs_f64() * 1000.0
    );

    // 验证 4K60 稳态：单帧平均耗时必须明显低于 16.67ms 帧预算，极限吞吐 >= 60 fps
    assert!(
        avg_ms < 16.67,
        "4K60 连续动态帧平均单帧耗时超过 16.67ms 帧预算: avg={avg_ms:.2}ms (P95={p95_ms:.2}ms)"
    );
    assert!(
        max_achievable_fps >= 60.0,
        "4K60 连续动态编码吞吐不足 60 fps: {max_achievable_fps:.1} fps"
    );

    // 抽样校验前 8 帧 4K 码流 Full Range 元数据与解码零告警
    if LocalBitstreamVerifierSink::ffmpeg_available() {
        let decoded = verifier_sink
            .verify_with_ffmpeg()
            .expect("4K HEVC 动态码流 ffmpeg 解码失败");
        assert_eq!(decoded.decoded_width, vis_w);
        assert_eq!(decoded.decoded_height, coded_h);
        assert_eq!(decoded.decoded_color_range, "pc");
        assert_eq!(decoded.frames.len(), 8);
        assert!(
            !decoded.ffmpeg_stderr.contains("[hevc @"),
            "4K HEVC 动态码流出现解码错误: {}",
            decoded.ffmpeg_stderr
        );
    }

    drop(gpu_ring);
    drop(preprocess);
    drop(encoder);

    // 额外通过 DesktopWirelessWorker 实测 60 Hz 节拍连续 4K 动态零拷贝推流（验证实际 push_fps ~60 fps，不再锁死 40.0 fps）
    struct PacedDynamic4kDmaBufProvider {
        _ctx: Arc<VulkanGpuContext>,
        ring: Vec<UploadedCpuImage>,
        next_idx: usize,
        frame_interval: Duration,
        next_deadline: Instant,
    }
    impl DesktopFrameProvider for PacedDynamic4kDmaBufProvider {
        fn next_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<CapturedDesktopFrame>, String> {
            let now = Instant::now();
            if now < self.next_deadline {
                let wait = self.next_deadline.saturating_duration_since(now);
                if wait > timeout {
                    std::thread::sleep(timeout);
                    return Ok(None);
                }
                std::thread::sleep(wait);
            }
            let now = Instant::now();
            self.next_deadline = (self.next_deadline + self.frame_interval).max(now);
            let slot = &self.ring[self.next_idx % self.ring.len()];
            self.next_idx = self.next_idx.wrapping_add(1);
            Ok(Some(CapturedDesktopFrame {
                tier: DesktopCaptureTier::ExtImageCopyCapture,
                width: slot.width,
                height: slot.height,
                timestamp_ns: MonotonicNs::now(),
                damage_rects: Vec::new(),
                backing: CapturedFrameBacking::PooledDmaBuf {
                    image: slot.image,
                    image_view: Some(slot.view),
                    vk_format: slot.format,
                    swap_rb: false,
                    flip_y: false,
                    lease: None,
                    _keepalive: None,
                },
            }))
        }
    }

    let mut uploader =
        FramePreprocessPass::new(Arc::clone(&ctx), 256, 256, PreprocessOutputFormat::Nv12)
            .expect("创建纹理上传助手失败");
    let mut worker_ring = Vec::with_capacity(4);
    for idx in 0..4u32 {
        let rgba = build_dynamic_4k_rgba(vis_w, vis_h, idx + 100);
        worker_ring.push(
            uploader
                .upload_cpu_pixels(&rgba, vis_w, vis_h, vis_w * 4, vk::Format::R8G8B8A8_UNORM)
                .expect("上传 worker 4K 动态纹理失败"),
        );
    }
    drop(uploader);

    let media_gate = Arc::new(MediaSessionGate::new());
    let grant = media_gate.grant();
    let session_gen = grant.generation();
    let (out_tx, mut out_rx) =
        mpsc::channel::<pico_agent::protocol_session::MediaOutboundItem>(256);
    let (tel_tx, mut tel_rx) = mpsc::channel::<WirelessStreamTelemetryUpdate>(64);
    let provider_slot = std::sync::Mutex::new(Some(Box::new(PacedDynamic4kDmaBufProvider {
        _ctx: Arc::clone(&ctx),
        ring: worker_ring,
        next_idx: 0,
        frame_interval: Duration::from_nanos(16_666_667),
        next_deadline: Instant::now(),
    }) as Box<dyn DesktopFrameProvider>));
    let factory: pico_agent::wireless_stream::DesktopFrameProviderFactory =
        Arc::new(move |_ctx, _w, _h| {
            provider_slot
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| "provider already taken".to_owned())
        });
    let worker = DesktopWirelessWorker::start(
        Arc::clone(&ctx),
        DesktopStreamWorkerParams {
            session_gen,
            display_id: "pico_phys_0".to_owned(),
            is_virtual_display: false,
            hmd_video_channel: 0x05,
            visible_width: vis_w,
            visible_height: vis_h,
            fps: 60,
            bitrate_kbps,
            codec: VideoCodecProfile::Hevc8Bit,
            active_video_tracks: 1,
            capture_config: DesktopCaptureConfig::default(),
        },
        Arc::clone(&media_gate),
        out_tx,
        None,
        tel_tx,
        Some(factory),
    )
    .expect("启动 4K60 DesktopWirelessWorker 失败");

    let stream_start = Instant::now();
    let mut received_frames = 0usize;
    let mut steady_push_fps = 0.0f32;
    let run_window = Duration::from_millis(2200);
    while stream_start.elapsed() < run_window {
        while out_rx.try_recv().is_ok() {
            received_frames += 1;
        }
        while let Ok(t) = tel_rx.try_recv() {
            if stream_start.elapsed() >= Duration::from_millis(1200) {
                steady_push_fps = steady_push_fps.max(t.push_fps);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let elapsed_s = stream_start.elapsed().as_secs_f64();
    let actual_fps = (received_frames as f64) / elapsed_s;
    worker.stop();

    eprintln!(
        "[4K60-worker] sustained 2.2s stream: received={received_frames} frames in {elapsed_s:.2}s -> actual_fps={actual_fps:.1} steady_telemetry_fps={steady_push_fps:.1}"
    );
    assert!(
        steady_push_fps >= 55.0,
        "DesktopWirelessWorker 4K60 连续动态推流稳态帧率未达到 ~60 fps（当前 {steady_push_fps:.1} fps，实际 {actual_fps:.1} fps）"
    );

    // 若当前 Wayland 会话支持 ext-image-copy-capture-v1，执行只读隔离 3 槽采集+编码实测（绝不改动宿主显示或活进程）
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && let Ok(mut src) =
            DesktopCaptureSource::open_auto(Arc::clone(&ctx), &DesktopCaptureConfig::default())
    {
        let mut wl_enc =
            VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("Wayland 4K 编码器创建失败");
        let mut wl_pre = FramePreprocessPass::new(
            Arc::clone(&ctx),
            vis_w,
            coded_h,
            PreprocessOutputFormat::Nv12,
        )
        .expect("Wayland 4K 预处理创建失败");
        wl_pre.set_color_range(VideoColorRange::Full);
        let mut wl_encode_ms = Vec::new();
        let wl_start = Instant::now();
        while wl_start.elapsed() < Duration::from_millis(1200) && wl_encode_ms.len() < 80 {
            if let Ok(Some(frame)) = src.capture_next_frame(Duration::from_millis(40)) {
                let t0 = Instant::now();
                let copy_target = wl_enc.prepare_input_target();
                if let CapturedFrameBacking::PooledDmaBuf {
                    image,
                    image_view,
                    vk_format,
                    swap_rb,
                    flip_y,
                    ..
                } = &frame.backing
                {
                    let mut pending = wl_pre
                        .submit_frame_async(
                            &PreprocessInputSource::Single {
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
                            },
                            Some((vis_w, vis_h)),
                            None,
                            Some(copy_target),
                        )
                        .expect("Wayland 3 槽零拷贝预处理失败");
                    let _ = wl_enc
                        .encode_prepared_frame(frame.timestamp_ns.as_ns())
                        .expect("Wayland 3 槽零拷贝编码失败");
                    pending.mark_gpu_completed();
                    drop(pending);
                    wl_encode_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
                drop(frame);
            }
        }
        if !wl_encode_ms.is_empty() {
            let mut s = wl_encode_ms.clone();
            s.sort_by(|a, b| a.total_cmp(b));
            let wl_avg = wl_encode_ms.iter().sum::<f64>() / (wl_encode_ms.len() as f64);
            eprintln!(
                "[4K60-wayland-live] tier={:?} frames={} avg={wl_avg:.2}ms P50={:.2}ms P95={:.2}ms",
                src.tier(),
                wl_encode_ms.len(),
                percentile_ms(&s, 0.50),
                percentile_ms(&s, 0.95),
            );
        }
    }
}

// =============================================================================
// 测试 3：双目 VR 左右眼流水提交（异步预处理 + 双眼重叠提交 -> 双眼编码回收）正确性验证
// =============================================================================

#[test]
fn real_gpu_stereo_vr_pipelined_dual_eye_encode_verify() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() || !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 Vulkan Video HEVC 或 ffmpeg");
        return;
    }

    let eye_w = 512u32;
    let eye_h = 512u32;
    let cfg = VideoEncoderConfig::new(VideoCodecProfile::Hevc8Bit, eye_w, eye_h, 90, 20_000_000);
    let mut left_enc = VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("左眼编码器失败");
    let mut right_enc = VulkanVideoBackend::new(Arc::clone(&ctx), cfg).expect("右眼编码器失败");
    let mut left_pre =
        FramePreprocessPass::new(Arc::clone(&ctx), eye_w, eye_h, PreprocessOutputFormat::Nv12)
            .expect("左眼预处理失败");
    let mut right_pre =
        FramePreprocessPass::new(Arc::clone(&ctx), eye_w, eye_h, PreprocessOutputFormat::Nv12)
            .expect("右眼预处理失败");

    // 左眼纯红，右眼纯蓝，验证流水重叠提交绝无左右眼串帧或 DPB 损坏
    let red_rgba = [240u8, 20, 20, 255].repeat((eye_w * eye_h) as usize);
    let blue_rgba = [20u8, 30, 240, 255].repeat((eye_w * eye_h) as usize);
    let left_tex = left_pre
        .upload_cpu_pixels(
            &red_rgba,
            eye_w,
            eye_h,
            eye_w * 4,
            vk::Format::R8G8B8A8_UNORM,
        )
        .expect("上传左眼纹理失败");
    let right_tex = right_pre
        .upload_cpu_pixels(
            &blue_rgba,
            eye_w,
            eye_h,
            eye_w * 4,
            vk::Format::R8G8B8A8_UNORM,
        )
        .expect("上传右眼纹理失败");

    let mut left_sink = LocalBitstreamVerifierSink::new();
    let mut right_sink = LocalBitstreamVerifierSink::new();

    for i in 0..8i64 {
        let pts = i * 11_111_111;
        // 1) 左眼预处理 + 左眼编码提交（不等待 Fence）
        let left_target = left_enc.prepare_input_target();
        let mut left_pending = left_pre
            .submit_frame_async(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: left_tex.image,
                        cached_view: Some(left_tex.view),
                        format: left_tex.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                None,
                None,
                Some(left_target),
            )
            .expect("左眼异步预处理提交失败");
        let left_inflight = left_enc
            .submit_prepared_frame(pts)
            .expect("左眼异步编码提交失败");

        // 2) 右眼紧接着预处理 + 右眼编码提交（与左眼 GPU 流水重叠）
        let right_target = right_enc.prepare_input_target();
        let mut right_pending = right_pre
            .submit_frame_async(
                &PreprocessInputSource::Single {
                    source: PreprocessTextureViewDesc {
                        image: right_tex.image,
                        cached_view: Some(right_tex.view),
                        format: right_tex.format,
                        array_layer: 0,
                        src_rect: PreprocessSourceRect::FULL,
                        current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    },
                    swap_rb: false,
                    flip_y: false,
                },
                None,
                None,
                Some(right_target),
            )
            .expect("右眼异步预处理提交失败");
        let right_inflight = right_enc
            .submit_prepared_frame(pts)
            .expect("右眼异步编码提交失败");

        // 3) 依次回收双眼编码结果并标记预处理完成
        let lpkt = left_enc
            .finish_submitted_frame(left_inflight)
            .expect("回收左眼编码失败");
        left_pending.mark_gpu_completed();
        drop(left_pending);

        let rpkt = right_enc
            .finish_submitted_frame(right_inflight)
            .expect("回收右眼编码失败");
        right_pending.mark_gpu_completed();
        drop(right_pending);

        left_sink.push(lpkt);
        right_sink.push(rpkt);
    }

    let left_dec = left_sink.verify_with_ffmpeg().expect("左眼解码失败");
    let right_dec = right_sink.verify_with_ffmpeg().expect("右眼解码失败");
    assert_eq!(left_dec.frames.len(), 8);
    assert_eq!(right_dec.frames.len(), 8);
    assert!(!left_dec.ffmpeg_stderr.contains("[hevc @"));
    assert!(!right_dec.ffmpeg_stderr.contains("[hevc @"));

    let l_rgb = left_dec.frames[7].region_mean_rgb(64, 64, 448, 448);
    let r_rgb = right_dec.frames[7].region_mean_rgb(64, 64, 448, 448);
    assert!(
        l_rgb[0] > 200.0 && l_rgb[1] < 50.0 && l_rgb[2] < 50.0,
        "左眼 P 帧颜色异常: {l_rgb:?}"
    );
    assert!(
        r_rgb[2] > 200.0 && r_rgb[0] < 50.0 && r_rgb[1] < 60.0,
        "右眼 P 帧颜色异常: {r_rgb:?}"
    );
}

// =============================================================================
// 测试 4：物理屏 60Hz / 虚拟屏 90Hz 协商上限 + 多线程 Tokio 非阻塞回收
// + push_fps >1s 归零 + DesktopStreamingHmdEvent Wi-Fi 遥测贯通验证
// =============================================================================

#[test]
fn physical_60hz_cap_and_hmd_wifi_telemetry_parsing_unit() {
    assert_eq!(PHYSICAL_DESKTOP_MAX_STREAM_FPS, 60);
    assert_eq!(VIRTUAL_DESKTOP_MAX_STREAM_FPS, 90);
    assert_eq!(clamp_desktop_stream_fps(120, false), 60);
    assert_eq!(clamp_desktop_stream_fps(90, false), 60);
    assert_eq!(clamp_desktop_stream_fps(60, false), 60);
    assert_eq!(clamp_desktop_stream_fps(120, true), 90);
    assert_eq!(clamp_desktop_stream_fps(90, true), 90);

    let phys = PhysicalDisplayInfo {
        display_id: "pico_phys_0".to_owned(),
        connector_name: "DP-2".to_owned(),
        display_name: "DP-2".to_owned(),
        native_width: 3840,
        native_height: 2160,
        logical_width: 3840,
        logical_height: 2160,
        stream_width: 3840,
        stream_height: 2160,
        refresh_hz: 120,
        origin_x: 0,
        origin_y: 0,
        rotation_clockwise_degree: 0,
        main_display: true,
        modes: vec![PhysicalDisplayMode {
            width: 3840,
            height: 2160,
            refresh_hz: 120,
        }],
    };
    let wire = phys.to_wire_display_info();
    assert_eq!(
        wire.refresh_rate_khz, 60,
        "120Hz 物理屏对外协商上报必须封顶 60Hz"
    );

    let hmd_ev = DesktopStreamingHmdEvent {
        wireless_channel: "149".to_owned(),
        wireless_rssi: "-48".to_owned(),
        wireless_speed: "1201".to_owned(),
        wireless_frequency: "5745".to_owned(),
        usb_type: String::new(),
        usb_speed: String::new(),
        display_names: vec!["DP-2".to_owned()],
        display_id: vec!["pico_phys_0".to_owned()],
    };
    let parsed = parse_hmd_link_telemetry(&hmd_ev);
    assert_eq!(parsed.wifi_band.as_deref(), Some("5 GHz"));
    assert_eq!(parsed.wifi_channel.as_deref(), Some("149"));
    assert_eq!(parsed.wifi_link_speed.as_deref(), Some("1201 Mbps"));
    assert_eq!(parsed.wifi_rssi_dbm, Some(-48));
    assert_eq!(parsed.wired_bandwidth, None);

    let hmd_6g = DesktopStreamingHmdEvent {
        wireless_channel: "37".to_owned(),
        wireless_rssi: "-52 dBm".to_owned(),
        wireless_speed: "2402 Mbps".to_owned(),
        wireless_frequency: "6135 MHz".to_owned(),
        usb_type: "USB 3.2".to_owned(),
        usb_speed: "5000".to_owned(),
        display_names: Vec::new(),
        display_id: Vec::new(),
    };
    let parsed_6g = parse_hmd_link_telemetry(&hmd_6g);
    assert_eq!(parsed_6g.wifi_band.as_deref(), Some("6 GHz"));
    assert_eq!(parsed_6g.wifi_channel.as_deref(), Some("37"));
    assert_eq!(parsed_6g.wifi_link_speed.as_deref(), Some("2402 Mbps"));
    assert_eq!(parsed_6g.wifi_rssi_dbm, Some(-52));
    assert_eq!(
        parsed_6g.wired_bandwidth.as_deref(),
        Some("USB 3.2 · 5 Gbps")
    );
}

struct BurstThenStallProvider {
    remaining: usize,
    stall_block_on_stop: Arc<AtomicBool>,
    rgba: Vec<u8>,
}
impl DesktopFrameProvider for BurstThenStallProvider {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String> {
        if self.remaining > 0 {
            self.remaining -= 1;
            std::thread::sleep(Duration::from_millis(10));
            return Ok(Some(CapturedDesktopFrame {
                tier: DesktopCaptureTier::WlrScreencopy,
                width: 128,
                height: 128,
                timestamp_ns: MonotonicNs::now(),
                damage_rects: Vec::new(),
                backing: CapturedFrameBacking::CpuPixels {
                    pixels: self.rgba.clone(),
                    stride_bytes: 128 * 4,
                    vk_format: vk::Format::R8G8B8A8_UNORM,
                    swap_rb: false,
                    flip_y: false,
                },
            }));
        }
        if self.stall_block_on_stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(120));
            return Ok(None);
        }
        std::thread::sleep(timeout.min(Duration::from_millis(20)));
        Ok(None)
    }
}

struct MockHmd {
    stream: TcpStream,
    rx_buf: BytesMut,
    ch0_seq: u32,
}

impl MockHmd {
    async fn connect_and_authorize(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.expect("连接隔离 TCP 失败");
        let mut hmd = Self {
            stream,
            rx_buf: BytesMut::with_capacity(64 * 1024),
            ch0_seq: 1,
        };
        let prc1 = Prc1Preamble::new([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        hmd.stream.write_all(&prc1.encode_frame()).await.unwrap();

        let req = ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "PERF-HMD-SN-001".to_owned(),
                device_name: "swan".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "5.12.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_perf_001".to_owned(),
                service_name: "StreamingServiceAndroid".to_owned(),
                service_version: DEFAULT_SERVICE_VERSION.to_owned(),
                service_type: ServiceType::Default.as_i32(),
            }),
            connection_id: "perf001".to_owned(),
            session_token: "perf-token-001".to_owned(),
        };
        let pkt = build_connect_peer_service_request(hmd.next_seq(), &req);
        hmd.send_raw(&pkt.encode_mux_frame().unwrap()).await;

        let mut got_connect_resp = false;
        let mut got_alloc_req = false;
        while !(got_connect_resp && got_alloc_req) {
            let f = hmd.recv_mux().await;
            if f.channel == CHANNEL_CH0 {
                match Ch0Packet::decode(&f.payload).unwrap() {
                    Ch0Packet::Response { .. } => got_connect_resp = true,
                    Ch0Packet::Request {
                        cmd: CMD_PROCESS_SERVICE_REQUEST,
                        seq,
                        payload,
                    } => {
                        let alloc = decode_allocate_switch_channel(&payload).unwrap();
                        assert_eq!(alloc.service_name, SWITCH_NAME_PICO_CONNECT);
                        let resp = build_allocate_switch_channel_response(seq);
                        hmd.send_raw(&resp.encode_mux_frame().unwrap()).await;
                        got_alloc_req = true;
                    }
                    _ => {}
                }
            }
        }
        let pdc_seq = hmd.next_seq();
        let pdc_req = build_allocate_switch_channel_request(pdc_seq, SWITCH_NAME_PDC, 2);
        hmd.send_raw(&pdc_req.encode_mux_frame().unwrap()).await;

        let mut got_reset_perm = false;
        let mut got_pdc_ack = false;
        while !(got_reset_perm && got_pdc_ack) {
            let f = hmd.recv_mux().await;
            if f.channel == CHANNEL_CH0 {
                if let Ok(Ch0Packet::Response { seq, .. }) = Ch0Packet::decode(&f.payload)
                    && seq == pdc_seq
                {
                    got_pdc_ack = true;
                }
            } else if f.channel == CHANNEL_DEFAULT_PICO_CONNECT
                && matches!(
                    decode_ch1_event(&f.payload),
                    Ok(Ch1EventEnvelope::PreAuth(
                        PreAuthCh1Event::ResetConnectPermission(_)
                    ))
                )
            {
                got_reset_perm = true;
            }
        }

        hmd.send_ch1(&Ch1EventEnvelope::PreAuth(
            PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                device_info: Some(DeviceInfo {
                    device_id: "PERF-HMD-SN-001".to_owned(),
                    device_name: "swan".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "5.12.0".to_owned(),
                }),
                connection_type: ConnectionType::Tcp.as_i32(),
                token: String::new(),
            }),
        ))
        .await;
        match hmd.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                assert_eq!(resp.result.unwrap().result_code, 0);
            }
            other => panic!("期望 ApplyConnectPermissionResponse, 实际: {other:?}"),
        }

        hmd.send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
            Box::new(ConnectToExternalDeviceRequest {
                external_device_info: None,
                connection_type: ConnectionType::Tcp.as_i32(),
                local_address: "127.0.0.1".to_owned(),
                peer_address: "127.0.0.1".to_owned(),
                is_only_km_reverse_control: false,
                hmd_device_info: Some(DeviceInfo {
                    device_id: "PERF-HMD-SN-001".to_owned(),
                    device_name: "swan".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "5.12.0".to_owned(),
                }),
                app_info: Some(PicoConnectAppInfo {
                    app_version_code: DEFAULT_APP_VERSION_CODE,
                    app_version_name: DEFAULT_APP_VERSION_NAME.to_owned(),
                    platform_type: "Android".to_owned(),
                    platform_version_name: "14".to_owned(),
                    cpu_model: String::new(),
                    memory_size: String::new(),
                    graphics_card: String::new(),
                }),
            }),
        )))
        .await;

        let mut got_connect_ok = false;
        let mut got_game_env = false;
        while !(got_connect_ok && got_game_env) {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(resp)) => {
                    assert_eq!(resp.result.unwrap().result_code, 0);
                    got_connect_ok = true;
                }
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(_)) => {
                    got_game_env = true;
                }
                _ => {}
            }
        }
        hmd
    }

    fn next_seq(&mut self) -> u32 {
        let s = self.ch0_seq;
        self.ch0_seq += 1;
        s
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }

    async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        let frame = encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap();
        self.send_raw(&frame).await;
    }

    async fn recv_mux(&mut self) -> MuxFrame {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(frame) = try_decode_mux_frame(&mut self.rx_buf).unwrap() {
                    return frame;
                }
                let n = self.stream.read_buf(&mut self.rx_buf).await.unwrap();
                assert!(n > 0, "TCP 对端意外断开");
            }
        })
        .await
        .expect("等待 MuxFrame 超时")
    }

    async fn recv_next_ch1(&mut self) -> Ch1EventEnvelope {
        loop {
            let f = self.recv_mux().await;
            if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                return decode_ch1_event(&f.payload).unwrap();
            }
        }
    }
}

async fn fetch_fresh_gui_snapshot(sock: &std::path::Path) -> DaemonStateView {
    let mut gui = UnixStream::connect(sock)
        .await
        .expect("连接隔离 gui.sock 失败");
    let hs = encode_control_frame(&ControlClientMessage::Handshake(ControlHandshake {
        client_version: IpcVersion::CURRENT,
        initial_log_level: DiagnosticLogLevel::Warn,
    }))
    .unwrap();
    gui.write_all(&hs).await.unwrap();
    let mut buf = BytesMut::with_capacity(16 * 1024);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut buf).unwrap() {
            let state = match msg {
                ControlServerMessage::HandshakeAck(ack) => Some(ack.initial_state),
                ControlServerMessage::StateSnapshot(s) => Some(*s),
                _ => None,
            };
            if let Some(s) = state {
                let _ = gui
                    .write_all(&encode_control_frame(&ControlClientMessage::Detach).unwrap())
                    .await;
                return s;
            }
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "等待 GUI StateSnapshot 超时");
        let n = tokio::time::timeout(rem, gui.read_buf(&mut buf))
            .await
            .expect("读取 gui.sock 超时")
            .unwrap();
        assert!(n > 0, "gui.sock 意外断开");
    }
}

#[test]
fn multithreaded_runtime_hmd_wifi_telemetry_push_fps_zeroing_and_nonblocking_stop() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] 缺少 Vulkan Video HEVC");
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("构建多线程 Tokio runtime 失败");

    rt.block_on(async {
        let dir = tempfile::tempdir().expect("创建临时隔离目录失败");
        let runtime_paths = RuntimePaths::from_dir(dir.path().join("pico-rs"));
        let gui_sock = runtime_paths.gui_socket();
        let slow_stop_flag = Arc::new(AtomicBool::new(false));
        let slow_stop_for_factory = Arc::clone(&slow_stop_flag);
        let provider_spawn_count = Arc::new(AtomicUsize::new(0));
        let provider_spawn_for_factory = Arc::clone(&provider_spawn_count);

        let mut cfg = AgentRuntimeConfig::production(runtime_paths);
        cfg.config_file_path = Some(dir.path().join("agent_config.json"));
        cfg.initial_connect_policy = Some(HostConnectPolicy {
            verification_mode: VerificationMode::Guest,
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: false,
            ..HostConnectPolicy::default()
        });
        cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        cfg.enable_udp_discovery = false;
        cfg.enable_mdns_discovery = false;
        cfg.enable_ksni_tray = false;
        cfg.enable_host_input_capture = false;
        cfg.ch0_keepalive_interval = Duration::from_secs(60);
        cfg.gui_launch_spec = GuiLaunchSpec {
            program: PathBuf::from("/bin/true"),
            args: Vec::new(),
            env: Vec::new(),
        };
        cfg.swapchain_alloc_mode = SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 };
        cfg.frame_consume_mode = FrameConsumeMode::DeferredAutoDrain;
        cfg.audio_backend = Some(Box::new(NullAudioBackend));
        cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
        cfg.tray_backend = Some(Box::new(NullTrayBackend));
        cfg.host_capabilities_override = Some(HostCapabilities {
            video_and_memory: pico_ipc::control::VideoAndMemoryCapabilities {
                available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
                supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
                vulkan_external_memory_dma_buf: true,
                vulkan_external_memory_opaque_fd: true,
                vulkan_external_semaphore_fd: true,
            },
            ..HostCapabilities::default()
        });
        cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
            display_id: "pico_phys_0".to_owned(),
            connector_name: "DP-2".to_owned(),
            display_name: "DP-2".to_owned(),
            native_width: 3840,
            native_height: 2160,
            logical_width: 3840,
            logical_height: 2160,
            stream_width: 3840,
            stream_height: 2160,
            refresh_hz: 120,
            origin_x: 0,
            origin_y: 0,
            rotation_clockwise_degree: 0,
            main_display: true,
            modes: vec![PhysicalDisplayMode {
                width: 3840,
                height: 2160,
                refresh_hz: 120,
            }],
        }]);
        cfg.shm_name = format!("pico-perf-60fps-{}", std::process::id());
        cfg.virtual_display_provider = Some(Arc::new(
            in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
        ));
        cfg.desktop_frame_provider_factory = Some(Arc::new(move |_ctx, _w, _h| {
            provider_spawn_for_factory.fetch_add(1, Ordering::AcqRel);
            Ok(Box::new(BurstThenStallProvider {
                remaining: 6,
                stall_block_on_stop: Arc::clone(&slow_stop_for_factory),
                rgba: [180u8, 60, 40, 255].repeat(128 * 128),
            }))
        }));

        let agent = start_agent_runtime(cfg)
            .await
            .expect("启动隔离 pico-agent 运行时失败");
        let mut hmd = MockHmd::connect_and_authorize(agent.main_tcp_addr).await;

        // 1) 请求以 120Hz 启动物理屏桌面串流，验证被封顶到 60Hz / 81,920 kbps
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
                request_id: "req-start-4k120".to_owned(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: "pico_phys_0".to_owned(),
                    resolution: Some(DisplayResolution {
                        width: 3840.0,
                        height: 2160.0,
                        scale: 1.0,
                    }),
                    frame_rate: 120,
                    bitrate_kbps: 163_840,
                    reason: None,
                    capture_resolution: None,
                }],
            }),
        ))
        .await;

        let mut got_start_resp = false;
        let mut got_set_param_req = false;
        while !(got_start_resp && got_set_param_req) {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(resp)) => {
                    let p = resp
                        .streaming_params
                        .first()
                        .expect("StartDisplayStreamingResponse 应返回协商参数");
                    assert_eq!(p.frame_rate, 60, "物理屏 120Hz 请求必须被封顶到 60Hz");
                    assert_eq!(
                        p.bitrate_kbps, 81_920,
                        "物理屏 4K@120 请求码率必须同步收敛到 81,920 kbps"
                    );
                    got_start_resp = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req)) => {
                    let sp = req.session_param.as_ref().expect("缺少 session_param");
                    let vt = sp.video_tracks.first().expect("缺少桌面 video_track");
                    let ct = sp.control_track.as_ref().expect("缺少 control_track");
                    hmd.send_ch1(&Ch1EventEnvelope::Auth(
                        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
                            SetStreamingSessionParamResponse {
                                request_id: req.request_id.clone(),
                                action_type: SessionActionType::Desktop.as_i32(),
                                session_param: Some(SessionParam {
                                    session_id: sp.session_id.clone(),
                                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                                    audio_tracks: Vec::new(),
                                    video_tracks: vec![VideoTrack {
                                        track_id: vt.track_id.clone(),
                                        display_or_eye_name: "pico_phys_0".to_owned(),
                                        codec_param: vt.codec_param.clone(),
                                        transport: Some(TransportParam {
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            direction: TrackDirection::Recv.as_i32(),
                                            channel_id: 5,
                                        }),
                                        framing: vt.framing.clone(),
                                        src_width: 3840,
                                        src_height: 2160,
                                        display_width: 3840,
                                        display_height: 2160,
                                    }],
                                    control_track: Some(ControlTrack {
                                        track_id: ct.track_id.clone(),
                                        transport: Some(TransportParam {
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            direction: TrackDirection::Duplex.as_i32(),
                                            channel_id: 6,
                                        }),
                                    }),
                                    udp_probe: None,
                                }),
                            },
                        )),
                    ))
                    .await;
                    got_set_param_req = true;
                }
                _ => {}
            }
        }

        // 验证 ChangeDisplayStreamingParamRequest 对物理屏同样封顶 60Hz
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::ChangeDisplayStreamingParamRequest(ChangeDisplayStreamingParamRequest {
                request_id: "req-chg-90".to_owned(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: "pico_phys_0".to_owned(),
                    resolution: Some(DisplayResolution {
                        width: 3840.0,
                        height: 2160.0,
                        scale: 1.0,
                    }),
                    frame_rate: 90,
                    bitrate_kbps: 122_880,
                    reason: None,
                    capture_resolution: None,
                }],
            }),
        ))
        .await;
        loop {
            if let Ch1EventEnvelope::Auth(AuthCh1Event::ChangeDisplayStreamingParamResponse(resp)) =
                hmd.recv_next_ch1().await
            {
                let p = resp
                    .streaming_params
                    .first()
                    .expect("ChangeDisplayStreamingParamResponse 应返回参数");
                assert_eq!(p.frame_rate, 60, "物理屏变更 90Hz 仍应封顶 60Hz");
                assert_eq!(p.bitrate_kbps, 81_920);
                break;
            }
        }

        // 验证新增虚拟屏保持最高 90Hz 上限
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "req-add-vd-90".to_owned(),
                frame_rate: 90,
            }),
        ))
        .await;
        loop {
            if let Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp)) =
                hmd.recv_next_ch1().await
            {
                let di = resp
                    .display_info
                    .expect("AddVirtualDisplayResponse 应返回 DisplayInfo");
                assert_eq!(di.refresh_rate_khz, 90, "虚拟屏必须保持最高 90Hz");
                break;
            }
        }

        // 2) 注入 DesktopStreamingHmdEvent 与 UpdateDesktopStreamingStatisticsEvent
        hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DesktopStreamingHmd(
            DesktopStreamingHmdEvent {
                wireless_channel: "149".to_owned(),
                wireless_rssi: "-48".to_owned(),
                wireless_speed: "1201".to_owned(),
                wireless_frequency: "5745".to_owned(),
                usb_type: String::new(),
                usb_speed: String::new(),
                display_names: vec!["DP-2".to_owned()],
                display_id: vec!["pico_phys_0".to_owned()],
            },
        )))
        .await;

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::UpdateDesktopStreamingStatistics(UpdateDesktopStreamingStatisticsEvent {
                total_rx_bitrate_kbps: 42_000,
                fps: 59,
                clock_offset_ms: 0,
                latency_or_decode_ms: 7,
                adjusted_ts_delta_ms: 0,
                display_stats: Vec::new(),
                active_flag_or_version: 1,
            }),
        ))
        .await;

        // 消费掉头显端收到的视频包，等待 6 帧全部推送完成并出现非零 push_fps + Wi-Fi 遥测
        let mut saw_nonzero_push_fps = false;
        let mut saw_all_burst_frames = false;
        let mut saw_wifi_telemetry = false;
        let poll_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < poll_deadline
            && !(saw_nonzero_push_fps && saw_all_burst_frames && saw_wifi_telemetry)
        {
            let mut drain = [0u8; 32768];
            let _ = tokio::time::timeout(Duration::from_millis(25), hmd.stream.read(&mut drain))
                .await;
            let snap = fetch_fresh_gui_snapshot(&gui_sock).await;
            let st = &snap.streaming_telemetry;
            if st.push_fps > 0.0 {
                saw_nonzero_push_fps = true;
            }
            if st.pushed_frame_count >= 6 {
                saw_all_burst_frames = true;
            }
            if st.wifi_band.as_deref() == Some("5 GHz")
                && st.wifi_channel.as_deref() == Some("149")
                && st.wifi_link_speed.as_deref() == Some("1201 Mbps")
                && st.wifi_rssi_dbm == Some(-48)
                && st.hmd_reported_fps == 59
                && st.target_fps == 60
            {
                saw_wifi_telemetry = true;
            }
        }
        assert!(saw_nonzero_push_fps, "初始推送后应观察到非零 push_fps");
        assert!(saw_all_burst_frames, "应等待 6 帧突发全部推送完成后再开始停帧计时");
        assert!(
            saw_wifi_telemetry,
            "DesktopStreamingHmdEvent 注入后状态快照必须呈现 Wi-Fi 频段/信道/速率/RSSI 与协商/头显帧率"
        );

        // 3) 停帧超过 1.25 秒，验证 push_fps 与 push_bitrate_kbps 准确衰减归零，同时保留 target_fps 与 hmd_reported_fps
        tokio::time::sleep(Duration::from_millis(1250)).await;
        let stalled_snap = fetch_fresh_gui_snapshot(&gui_sock).await;
        let st = &stalled_snap.streaming_telemetry;
        assert_eq!(st.mode, ActiveStreamingMode::Desktop);
        assert_eq!(
            st.push_fps, 0.0,
            "超过 1 秒无新帧后 push_fps 必须归零（当前 {}）",
            st.push_fps
        );
        assert_eq!(st.push_bitrate_kbps, 0);
        assert_eq!(st.target_fps, 60);
        assert_eq!(st.hmd_reported_fps, 59);
        assert!(
            st.desktop_displays
                .iter()
                .all(|d| d.fps == 0 && d.target_fps == 60),
            "单屏停帧后实际 fps 必须归零且保留 target_fps=60: {:?}",
            st.desktop_displays
        );
        assert_eq!(st.wifi_band.as_deref(), Some("5 GHz"));
        assert_eq!(st.wifi_link_speed.as_deref(), Some("1201 Mbps"));
        assert_eq!(st.wifi_rssi_dbm, Some(-48));

        // 4) 开启慢收尾标志并请求优雅停机，验证多线程 Tokio 异步回收无挂死、无悬空线程
        slow_stop_flag.store(true, Ordering::Release);
        agent.shutdown().await;
        assert_eq!(provider_spawn_count.load(Ordering::Acquire), 1);
    });
}

// =============================================================================
// 6. 跨特性联合回归：真实 GPU 4K60 并行流水线 + ABR 在线调码率 + 双向音频 +
//    DesktopStreamingHmdEvent / UpdateDesktopStreamingStatistics + 优雅停服排空
// =============================================================================

#[derive(Debug, Default)]
struct JointAudioProbeState {
    downlink_modes: Vec<DownlinkCaptureMode>,
    stop_calls: usize,
}

#[derive(Debug)]
struct JointAudioProbeBackend {
    state: Arc<std::sync::Mutex<JointAudioProbeState>>,
}

impl AudioIoBackend for JointAudioProbeBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn stop_streams(&mut self) {
        self.state.lock().unwrap().stop_calls += 1;
    }
    fn configure_downlink_capture(
        &mut self,
        mode: DownlinkCaptureMode,
        _pcm_tx: Option<mpsc::Sender<PcmFrame10ms>>,
    ) -> Result<(), AudioError> {
        self.state.lock().unwrap().downlink_modes.push(mode);
        Ok(())
    }
}

struct Joint4k60PacedProvider {
    _ctx: Arc<VulkanGpuContext>,
    ring: Vec<UploadedCpuImage>,
    next_idx: usize,
    frame_interval: Duration,
    next_deadline: Instant,
    slow_drop_flag: Arc<AtomicBool>,
    dropped_flag: Arc<AtomicBool>,
}

impl DesktopFrameProvider for Joint4k60PacedProvider {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String> {
        let now = Instant::now();
        if now < self.next_deadline {
            let wait = self.next_deadline.saturating_duration_since(now);
            if wait > timeout {
                std::thread::sleep(timeout);
                return Ok(None);
            }
            std::thread::sleep(wait);
        }
        let now = Instant::now();
        self.next_deadline = (self.next_deadline + self.frame_interval).max(now);
        let slot = &self.ring[self.next_idx % self.ring.len()];
        self.next_idx = self.next_idx.wrapping_add(1);
        Ok(Some(CapturedDesktopFrame {
            tier: DesktopCaptureTier::ExtImageCopyCapture,
            width: slot.width,
            height: slot.height,
            timestamp_ns: MonotonicNs::now(),
            damage_rects: Vec::new(),
            backing: CapturedFrameBacking::PooledDmaBuf {
                image: slot.image,
                image_view: Some(slot.view),
                vk_format: slot.format,
                swap_rb: false,
                flip_y: false,
                lease: None,
                _keepalive: None,
            },
        }))
    }
}

impl Drop for Joint4k60PacedProvider {
    fn drop(&mut self) {
        if self.slow_drop_flag.load(Ordering::Acquire) {
            // 故意长于 flush_and_close(100ms)，验证 graceful_shutdown_core_transport 先 drain_retiring_workers 再关 TCP
            std::thread::sleep(Duration::from_millis(140));
        }
        self.dropped_flag.store(true, Ordering::Release);
    }
}

#[test]
fn joint_real_gpu_4k60_abr_hmd_telemetry_audio_and_graceful_shutdown() {
    let _gpu_guard = PERF_GPU_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if !ctx.supports_vulkan_video_h265() {
        eprintln!("[skip] 缺少 Vulkan Video HEVC");
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("构建多线程 Tokio runtime 失败");

    rt.block_on(async {
        let dir = tempfile::tempdir().expect("创建临时隔离目录失败");
        let runtime_paths = RuntimePaths::from_dir(dir.path().join("pico-rs"));
        let gui_sock = runtime_paths.gui_socket();
        let audio_state = Arc::new(std::sync::Mutex::new(JointAudioProbeState::default()));
        let slow_drop_flag = Arc::new(AtomicBool::new(false));
        let slow_drop_for_factory = Arc::clone(&slow_drop_flag);
        let provider_dropped_flag = Arc::new(AtomicBool::new(false));
        let provider_dropped_for_factory = Arc::clone(&provider_dropped_flag);

        let mut cfg = AgentRuntimeConfig::production(runtime_paths);
        cfg.config_file_path = Some(dir.path().join("agent_config.json"));
        cfg.initial_connect_policy = Some(HostConnectPolicy {
            verification_mode: VerificationMode::Guest,
            confirm_wireless_connect: false,
            auto_connect: false,
            auto_km_reverse_control: false,
            ..HostConnectPolicy::default()
        });
        cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        cfg.enable_udp_discovery = false;
        cfg.enable_mdns_discovery = false;
        cfg.enable_ksni_tray = false;
        cfg.enable_host_input_capture = false;
        cfg.ch0_keepalive_interval = Duration::from_secs(60);
        cfg.gui_launch_spec = GuiLaunchSpec {
            program: PathBuf::from("/bin/true"),
            args: Vec::new(),
            env: Vec::new(),
        };
        cfg.swapchain_alloc_mode = SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 };
        cfg.frame_consume_mode = FrameConsumeMode::DeferredAutoDrain;
        cfg.audio_backend = Some(Box::new(JointAudioProbeBackend {
            state: Arc::clone(&audio_state),
        }));
        cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
        cfg.tray_backend = Some(Box::new(NullTrayBackend));
        cfg.host_capabilities_override = Some(HostCapabilities {
            video_and_memory: pico_ipc::control::VideoAndMemoryCapabilities {
                available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
                supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
                vulkan_external_memory_dma_buf: true,
                vulkan_external_memory_opaque_fd: true,
                vulkan_external_semaphore_fd: true,
            },
            ..HostCapabilities::default()
        });
        cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
            display_id: "pico_phys_0".to_owned(),
            connector_name: "DP-2".to_owned(),
            display_name: "DP-2".to_owned(),
            native_width: 3840,
            native_height: 2160,
            logical_width: 3840,
            logical_height: 2160,
            stream_width: 3840,
            stream_height: 2160,
            refresh_hz: 120,
            origin_x: 0,
            origin_y: 0,
            rotation_clockwise_degree: 0,
            main_display: true,
            modes: vec![PhysicalDisplayMode {
                width: 3840,
                height: 2160,
                refresh_hz: 120,
            }],
        }]);
        cfg.shm_name = format!("pico-perf-joint-4k60-abr-{}", std::process::id());
        cfg.desktop_frame_provider_factory = Some(Arc::new(move |gpu_ctx, w, h| {
            let mut uploader =
                FramePreprocessPass::new(Arc::clone(gpu_ctx), 256, 256, PreprocessOutputFormat::Nv12)
                    .map_err(|e| format!("create joint uploader failed: {e}"))?;
            let mut ring = Vec::with_capacity(2);
            for idx in 0..2u32 {
                let rgba = build_dynamic_4k_rgba(w, h, idx + 200);
                let img = uploader
                    .upload_cpu_pixels(&rgba, w, h, w * 4, vk::Format::R8G8B8A8_UNORM)
                    .map_err(|e| format!("upload joint 4k image failed: {e}"))?;
                ring.push(img);
            }
            drop(uploader);
            Ok(Box::new(Joint4k60PacedProvider {
                _ctx: Arc::clone(gpu_ctx),
                ring,
                next_idx: 0,
                frame_interval: Duration::from_nanos(16_666_667),
                next_deadline: Instant::now(),
                slow_drop_flag: Arc::clone(&slow_drop_for_factory),
                dropped_flag: Arc::clone(&provider_dropped_for_factory),
            }))
        }));

        let agent = start_agent_runtime(cfg)
            .await
            .expect("启动联合回归隔离 pico-agent 运行时失败");
        let mut hmd = MockHmd::connect_and_authorize(agent.main_tcp_addr).await;

        // 通过 GUI IPC 开启自动码率（ABR）与头显音频输出模式
        {
            let mut sock = UnixStream::connect(&gui_sock)
                .await
                .expect("连接 gui.sock 发送串流设置失败");
            let hs = ControlClientMessage::Handshake(ControlHandshake {
                client_version: IpcVersion::CURRENT,
                initial_log_level: DiagnosticLogLevel::Warn,
            });
            sock.write_all(&encode_control_frame(&hs).unwrap())
                .await
                .unwrap();
            let mut gbuf = BytesMut::new();
            let mut got_ack = false;
            while !got_ack {
                let mut tmp = [0u8; 4096];
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                gbuf.extend_from_slice(&tmp[..n]);
                while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut gbuf)
                    .unwrap()
                {
                    if matches!(msg, ControlServerMessage::HandshakeAck(_)) {
                        got_ack = true;
                        break;
                    }
                }
            }
            let req = ControlClientMessage::Request {
                request_id: 1,
                command: ControlCommand::UpdateStreamingSettings(StreamingSettings {
                    game_auto_bitrate: true,
                    audio_output: AudioOutputMode::Hmd,
                    ..StreamingSettings::default()
                }),
            };
            sock.write_all(&encode_control_frame(&req).unwrap())
                .await
                .unwrap();
            let mut got_resp = false;
            while !got_resp {
                let mut tmp = [0u8; 4096];
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                gbuf.extend_from_slice(&tmp[..n]);
                while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(&mut gbuf)
                    .unwrap()
                {
                    if let ControlServerMessage::Response {
                        request_id: 1,
                        result,
                    } = msg
                    {
                        assert!(result.is_ok(), "UpdateStreamingSettings failed: {result:?}");
                        got_resp = true;
                        break;
                    }
                }
            }
        }

        // 1) 启动 4K 物理屏串流（请求 120Hz -> 应钳制到 60Hz / 81,920 kbps），同时协商 Ch 0x03 下行音频 + Ch 0x05 视频 + Ch 0x06 控制
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
                request_id: "req-joint-4k60".to_owned(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: "pico_phys_0".to_owned(),
                    resolution: Some(DisplayResolution {
                        width: 3840.0,
                        height: 2160.0,
                        scale: 1.0,
                    }),
                    frame_rate: 120,
                    bitrate_kbps: 163_840,
                    reason: None,
                    capture_resolution: None,
                }],
            }),
        ))
        .await;

        let mut got_start_resp = false;
        let mut got_set_param_req = false;
        while !(got_start_resp && got_set_param_req) {
            match hmd.recv_next_ch1().await {
                Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(resp)) => {
                    let p = resp.streaming_params.first().expect("缺少协商参数");
                    assert_eq!(p.frame_rate, 60);
                    assert_eq!(p.bitrate_kbps, 81_920);
                    got_start_resp = true;
                }
                Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(req)) => {
                    let sp = req.session_param.as_ref().expect("缺少 session_param");
                    let vt = sp.video_tracks.first().expect("缺少桌面 video_track");
                    let ct = sp.control_track.as_ref().expect("缺少 control_track");
                    let at_spk = sp.audio_tracks.first().expect("缺少 speaker audio_track");
                    hmd.send_ch1(&Ch1EventEnvelope::Auth(
                        AuthCh1Event::SetStreamingSessionParamResponse(Box::new(
                            SetStreamingSessionParamResponse {
                                request_id: req.request_id.clone(),
                                action_type: SessionActionType::Desktop.as_i32(),
                                session_param: Some(SessionParam {
                                    session_id: sp.session_id.clone(),
                                    session_name: DEFAULT_SESSION_NAME.to_owned(),
                                    audio_tracks: vec![AudioTrack {
                                        track_id: at_spk.track_id.clone(),
                                        codec_param: Some(AudioCodecParam::default_pcm_48k_stereo()),
                                        transport: Some(TransportParam {
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            direction: TrackDirection::Recv.as_i32(),
                                            channel_id: 3,
                                        }),
                                        framing: Some(StreamFramingParam {
                                            mode: DEFAULT_STREAM_FRAMING_MODE,
                                        }),
                                    }],
                                    video_tracks: vec![VideoTrack {
                                        track_id: vt.track_id.clone(),
                                        display_or_eye_name: "pico_phys_0".to_owned(),
                                        codec_param: vt.codec_param.clone(),
                                        transport: Some(TransportParam {
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            direction: TrackDirection::Recv.as_i32(),
                                            channel_id: 5,
                                        }),
                                        framing: vt.framing.clone(),
                                        src_width: 3840,
                                        src_height: 2160,
                                        display_width: 3840,
                                        display_height: 2160,
                                    }],
                                    control_track: Some(ControlTrack {
                                        track_id: ct.track_id.clone(),
                                        transport: Some(TransportParam {
                                            connection_type: ConnectionType::Tcp.as_i32(),
                                            direction: TrackDirection::Duplex.as_i32(),
                                            channel_id: 6,
                                        }),
                                    }),
                                    udp_probe: None,
                                }),
                            },
                        )),
                    ))
                    .await;
                    got_set_param_req = true;
                }
                _ => {}
            }
        }

        // 2) 注入 DesktopStreamingHmdEvent + UpdateDesktopStreamingStatisticsEvent + 下行音频 PCM
        hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DesktopStreamingHmd(
            DesktopStreamingHmdEvent {
                wireless_channel: "149".to_owned(),
                wireless_rssi: "-48".to_owned(),
                wireless_speed: "1201".to_owned(),
                wireless_frequency: "5745".to_owned(),
                usb_type: "USB 3.2".to_owned(),
                usb_speed: "5000".to_owned(),
                display_names: vec!["DP-2".to_owned()],
                display_id: vec!["pico_phys_0".to_owned()],
            },
        )))
        .await;
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::UpdateDesktopStreamingStatistics(UpdateDesktopStreamingStatisticsEvent {
                total_rx_bitrate_kbps: 45_000,
                fps: 60,
                clock_offset_ms: 0,
                latency_or_decode_ms: 6,
                adjusted_ts_delta_ms: 0,
                display_stats: Vec::new(),
                active_flag_or_version: 1,
            }),
        ))
        .await;

        // 触发一帧 10ms 有效音调下行 PCM，验证与 4K60 视频并行经 Ch 0x03 发出
        let mut tone_pcm = Vec::with_capacity(AUDIO_PCM_10MS_BYTES);
        for _ in 0..(AUDIO_PCM_10MS_BYTES / 2) {
            tone_pcm.extend_from_slice(&4000i16.to_le_bytes());
        }
        let (audio_tx, audio_rx) = oneshot::channel();
        agent
            .control_tx
            .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
                pcm: tone_pcm,
                reply: audio_tx,
            })
            .await
            .unwrap();
        let mut audio_sent = audio_rx.await.unwrap();
        let mut saw_audio_ch3 = false;
        let mut last_video_fidx: Option<u32> = None;
        let mut pre_abr_video_frames = 0usize;

        let warmup_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < warmup_deadline && (pre_abr_video_frames < 5 || !saw_audio_ch3) {
            if audio_sent == 0 {
                let mut tone = Vec::with_capacity(AUDIO_PCM_10MS_BYTES);
                for _ in 0..(AUDIO_PCM_10MS_BYTES / 2) {
                    tone.extend_from_slice(&4000i16.to_le_bytes());
                }
                let (tx, rx) = oneshot::channel();
                agent
                    .control_tx
                    .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
                        pcm: tone,
                        reply: tx,
                    })
                    .await
                    .unwrap();
                audio_sent = rx.await.unwrap();
            }
            let frame = hmd.recv_mux().await;
            if frame.channel == 3 && frame.payload.len() == AUDIO_PCM_10MS_BYTES {
                saw_audio_ch3 = true;
            } else if frame.channel == 5 {
                let (hdr, _bs) =
                    split_video_frame_payload(&frame.payload).expect("解析 4K60 视频帧头失败");
                if let Some(prev) = last_video_fidx {
                    assert_eq!(hdr.frame_index, prev + 1);
                }
                last_video_fidx = Some(hdr.frame_index);
                pre_abr_video_frames += 1;
            }
        }
        assert!(saw_audio_ch3, "4K60 串流期间下行 Ch 0x03 音频帧必须正常发出");
        assert!(
            pre_abr_video_frames >= 5,
            "真实 GPU 4K60 工作线程应持续输出 HEVC 帧"
        );
        {
            let ast = audio_state.lock().unwrap();
            assert!(
                ast.downlink_modes
                    .iter()
                    .any(|m| *m != DownlinkCaptureMode::Disabled),
                "音频后端应在桌面串流协商 Ch 0x03 后激活下行采集"
            );
        }

        // 3) L3：桌面 4K60 模式下 ABR 固定禁用，即使注入 8% 丢包也保持原码率上限 81,920 kbps 且不重置 frame_index
        let (abr_tx, abr_rx) = oneshot::channel();
        agent
            .control_tx
            .send(RuntimeControlCommand::EvaluateAbrSample {
                sample: AbrSignalSample {
                    now_ms: 20_000,
                    rtt_us: Some(7_000),
                    window_loss_ratio: 0.08,
                    queue_depth: 0,
                    queue_capacity: 512,
                    queue_dropped_delta: 0,
                    queue_wait_ms: 0,
                },
                reply: abr_tx,
            })
            .await
            .unwrap();
        let decision = abr_rx.await.unwrap();
        assert!(
            !decision.active,
            "Desktop 4K60 mode must keep ABR disabled per official AbrSessionRuntime"
        );
        assert_eq!(decision.ceiling_bitrate_kbps, 81_920);
        assert_eq!(decision.target_bitrate_kbps, 81_920);

        // 验证真实 GPU 4K60 DesktopWirelessWorker 保持 81,920 kbps 且帧号严格连续
        let bitrate_deadline = Instant::now() + Duration::from_secs(4);
        let mut applied_ok = false;
        let mut post_abr_video_frames = 0usize;
        while Instant::now() < bitrate_deadline && (!applied_ok || post_abr_video_frames < 5) {
            if let Ok(frame) =
                tokio::time::timeout(Duration::from_millis(30), hmd.recv_mux()).await
                && frame.channel == 5
            {
                let (hdr, _bs) =
                    split_video_frame_payload(&frame.payload).expect("解析桌面视频帧头失败");
                if let Some(prev) = last_video_fidx {
                    assert_eq!(
                        hdr.frame_index,
                        prev + 1,
                        "桌面 4K60 视频推流不得重置 frame_index"
                    );
                }
                last_video_fidx = Some(hdr.frame_index);
                post_abr_video_frames += 1;
            }
            let (q_tx, q_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryDesktopWorkerBitrates(q_tx))
                .await
                .unwrap();
            let bitrates = q_rx.await.unwrap();
            if bitrates.get("pico_phys_0").copied() == Some(81_920) {
                applied_ok = true;
            }
        }
        assert!(
            applied_ok,
            "真实 GPU 4K60 DesktopWirelessWorker 在桌面态必须保持原生 81,920 kbps 码率不被误降速"
        );
        assert!(
            post_abr_video_frames >= 5,
            "ABR 调码率后 4K60 视频推流必须保持连续递增 frame_index"
        );

        // 4) 桌面态触发 EmitAutoRatePanelNow：验证仅按桌面 ceiling_kbps (81,920) 刷新本地遥测 qosRatio (45000 / 81920)，
        //    绝不向 ControlTrack Ch 0x06 发送 ChangeConfigEvent(autoRatePanel)，且 GUI IPC 快照同时保留 ABR + Wi-Fi 遥测
        agent
            .control_tx
            .send(RuntimeControlCommand::EmitAutoRatePanelNow)
            .await
            .unwrap();
        let quiet_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < quiet_deadline {
            if let Ok(frame) =
                tokio::time::timeout(Duration::from_millis(25), hmd.recv_mux()).await
            {
                if frame.channel == 5 {
                    let (hdr, _) = split_video_frame_payload(&frame.payload).unwrap();
                    if let Some(prev) = last_video_fidx {
                        assert_eq!(hdr.frame_index, prev + 1);
                    }
                    last_video_fidx = Some(hdr.frame_index);
                } else if frame.channel == 6
                    && let Ok(SessionControlEvent::ChangeConfig(cfg_ev)) =
                        decode_session_control_event(&frame.payload)
                {
                    assert!(
                        !cfg_ev.config_json_string.contains("autoRatePanel"),
                        "Desktop 4K60 mode MUST NOT emit ChangeConfigEvent(autoRatePanel) on Ch 0x06"
                    );
                }
            }
        }

        // 再次注入新的 DesktopStreamingHmdEvent，验证更新 Wi-Fi 遥测绝不覆盖已生效 ABR 状态
        hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::DesktopStreamingHmd(
            DesktopStreamingHmdEvent {
                wireless_channel: "37".to_owned(),
                wireless_rssi: "-62".to_owned(),
                wireless_speed: "2402".to_owned(),
                wireless_frequency: "6135".to_owned(),
                usb_type: "USB 3.2".to_owned(),
                usb_speed: "5000".to_owned(),
                display_names: vec!["DP-2".to_owned()],
                display_id: vec!["pico_phys_0".to_owned()],
            },
        )))
        .await;

        let mut joint_snap_ok = false;
        let snap_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < snap_deadline {
            let _ = tokio::time::timeout(Duration::from_millis(20), hmd.recv_mux()).await;
            let snap = fetch_fresh_gui_snapshot(&gui_sock).await;
            let st = &snap.streaming_telemetry;
            if st.wifi_band.as_deref() == Some("6 GHz")
                && st.wifi_channel.as_deref() == Some("37")
                && st.wifi_link_speed.as_deref() == Some("2402 Mbps")
                && st.wifi_rssi_dbm == Some(-62)
                && st.wired_bandwidth.as_deref() == Some("USB 3.2 · 5 Gbps")
                && st.visible_width == 3840
                && st.visible_height == 2160
                && st.coded_height == 2176
                && st.target_fps == 60
                && st.hmd_reported_fps == 60
                && !st.abr_active
                && st.target_bitrate_kbps == 81_920
                && st.abr_ceiling_bitrate_kbps == 81_920
                && (st.abr_qos_ratio - (45_000.0 / 81_920.0)).abs() < 1e-6
            {
                joint_snap_ok = true;
                break;
            }
        }
        assert!(
            joint_snap_ok,
            "GUI IPC StreamingTelemetryView 必须同时完整保留 4K60、ABR 与最新 Wi-Fi/有线链路遥测"
        );

        // 5) 开启慢释放（140ms > flush_and_close 100ms），执行优雅停服并核验：
        //    退休 4K60 工作线程完全退出、音频后端停流、且对端在干净 TCP EOF 前完整收到 DisconnectRequest 尾包
        slow_drop_flag.store(true, Ordering::Release);
        let mut peer_stream = hmd.stream;
        let mut peer_buf = hmd.rx_buf;
        let dropped_for_reader = Arc::clone(&provider_dropped_flag);
        let peer_reader = tokio::spawn(async move {
            let mut saw_disconnect = false;
            loop {
                while let Some(mux) =
                    try_decode_mux_frame(&mut peer_buf).expect("停服尾包 mux 解码失败")
                {
                    if mux.channel == CHANNEL_DEFAULT_PICO_CONNECT
                        && let Ok(Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_))) =
                            decode_ch1_event(&mux.payload)
                    {
                        saw_disconnect = true;
                    }
                }
                let mut tmp = [0u8; 16384];
                let n = peer_stream.read(&mut tmp).await.expect("读取停服尾包失败");
                if n == 0 {
                    break;
                }
                peer_buf.extend_from_slice(&tmp[..n]);
            }
            let saw_provider_dropped_at_eof = dropped_for_reader.load(Ordering::Acquire);
            (saw_disconnect, saw_provider_dropped_at_eof, peer_buf.is_empty())
        });

        agent.shutdown().await;

        let (saw_disconnect, saw_provider_dropped_at_eof, clean_frame_boundary) =
            tokio::time::timeout(Duration::from_secs(5), peer_reader)
                .await
                .expect("优雅停服后对端应在超时内收到干净 TCP EOF")
                .expect("peer_reader 任务异常退出");
        assert!(
            saw_provider_dropped_at_eof,
            "优雅停服必须先 drain_retiring_workers 等 4K60 编码工作线程彻底退出再关闭 TCP"
        );
        assert!(
            saw_disconnect,
            "优雅停服后对端必须在干净 EOF 前完整收到 DisconnectRequest 尾包"
        );
        assert!(clean_frame_boundary, "停服尾包流边界必须完整");
        assert!(
            audio_state.lock().unwrap().stop_calls >= 1,
            "优雅停服必须调用音频后端 stop_streams 回收双向 PipeWire 资源"
        );
    });
}
