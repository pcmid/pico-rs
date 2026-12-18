//! M2-A 真实 GPU / OpenXR 零拷贝 `SYNC_FD` / Vulkan Video 硬编 / 原生 Wayland 桌面抓屏端到端验证。
//!
//! 隔离红线：
//! - 所有隔离服务端 Socket、配置与 `restore_token` 存储路径一律指向 `tempfile::tempdir()`；
//! - 绝不触碰宿主机正在运行的 `pico-gui` / `pico-agent`、`/run/user/$UID/pico-rs` 或 `~/.config`；
//! - 仅以只读/客户端方式连接本机 Vulkan 设备与 `$WAYLAND_DISPLAY`，绝不修改宿主真实物理显示模式；
//! - 零显卡型号硬编码、零合成器名称硬编码。

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::fs;
use std::io::Cursor;
use std::mem::{size_of, transmute};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::io::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ash::vk::{self, Handle as _};
use openxr_sys::Handle as _;
use openxr_sys::platform::{
    VkDevice, VkDeviceCreateInfo, VkGetInstanceProcAddr, VkInstance, VkInstanceCreateInfo,
    VkPhysicalDevice, VkResult,
};
use openxr_sys::{
    ApplicationInfo, CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION,
    CompositionLayerBaseHeader, CompositionLayerFlags, CompositionLayerProjection,
    CompositionLayerProjectionView, EnvironmentBlendMode, Extent2Di, FormFactor, Fovf,
    FrameBeginInfo, FrameEndInfo, FrameState, FrameWaitInfo, GraphicsBindingVulkanKHR,
    GraphicsRequirementsVulkanKHR, Instance, InstanceCreateFlags, InstanceCreateInfo,
    NegotiateLoaderInfo, NegotiateRuntimeRequest, Offset2Di, Posef, Quaternionf, Rect2Di,
    ReferenceSpaceCreateInfo, ReferenceSpaceType, Result as XrResult, Session, SessionBeginInfo,
    SessionCreateFlags, SessionCreateInfo, Space, Swapchain, SwapchainCreateFlags,
    SwapchainCreateInfo, SwapchainImageAcquireInfo, SwapchainImageBaseHeader,
    SwapchainImageReleaseInfo, SwapchainImageVulkanKHR, SwapchainImageWaitInfo, SwapchainSubImage,
    SwapchainUsageFlags, SystemGetInfo, SystemId, Vector3f, Version, ViewConfigurationType,
    VulkanDeviceCreateInfoKHR, VulkanGraphicsDeviceGetInfoKHR, VulkanInstanceCreateInfoKHR, pfn,
};
use pico_agent::audio::AudioIoBackend;
use pico_agent::capabilities::{
    PhysicalDisplayInfo, probe_host_capabilities, probe_physical_displays,
    probe_physical_displays_from,
};
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::connection_slot::{AuthorizedSession, VirtualDisplayRecord};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::desktop_capture::{
    DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888, DesktopCaptureConfig,
    DesktopCaptureError, DesktopCaptureSource, DesktopCaptureTier, DesktopStreamPipeline,
    PipeWireFormatOffer, RestoreTokenStore, build_pipewire_buffers_param_pod,
    build_pipewire_enum_format_pods, call_portal_request_with_presubscribe,
    map_drm_fourcc_to_vk_format, parse_pipewire_negotiated_format_pod,
    portal_request_path_for_sender, probe_wayland_capture_tiers_from_env,
};
use pico_agent::gpu_vulkan::{SwapchainExportKind, VulkanGpuContext};
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessSourceRect, PreprocessTextureViewDesc,
};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use pico_ipc::control::{VideoCodecCapability, VideoEncoderBackendKind, VirtualDisplayDesc};
use pico_ipc::render::{
    AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest, CreateSwapchainRequest,
    DestroySessionRequest, DestroySwapchainRequest, EndFrameRequest, FrameSyncDesc,
    ProjectionLayerDesc, ProjectionViewDesc, ReleaseSwapchainImageRequest, RenderClientError,
    RenderIpcClient, RenderRpcError, SwapchainSubImageRect, WaitFrameRequest,
    WaitSwapchainImageRequest,
};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, decode_ch1_event, encode_ch1_event};
use pico_protocol::clipboard::{NormalizedClipboard, RawClipboardCandidate};
use pico_protocol::messages::{DisplayResolution, SetDisplayResolutionRequest};
use tokio::sync::{mpsc, oneshot};

#[path = "common/bitstream_verifier.rs"]
mod bitstream_verifier;
use bitstream_verifier::{DecodedRgbFrame, LocalBitstreamVerifierSink};

static GPU_E2E_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// =============================================================================
// 公共测试辅助：无污染隔离探针与四象限特征校验图
// =============================================================================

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
    fn write_normalized(&self, _content: &NormalizedClipboard) -> Result<(), ClipboardError> {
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

fn build_four_quadrant_rgba(width: u32, height: u32, frame_idx: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    let hw = width / 2;
    let hh = height / 2;
    let marker_x = (width / 2).saturating_sub(12) + (frame_idx % 6) * 4;
    let marker_y = (height / 2).saturating_sub(4);

    for y in 0..height {
        for x in 0..width {
            let off = ((y as usize) * (width as usize) + (x as usize)) * 4;
            let (r, g, b) =
                if x >= marker_x && x < marker_x + 4 && y >= marker_y && y < marker_y + 8 {
                    (245u8, 245u8, 245u8)
                } else if y < hh && x < hw {
                    (235u8, 30u8, 30u8)
                } else if y < hh && x >= hw {
                    (30u8, 225u8, 40u8)
                } else if y >= hh && x < hw {
                    (30u8, 60u8, 235u8)
                } else {
                    (235u8, 225u8, 35u8)
                };
            pixels[off] = r;
            pixels[off + 1] = g;
            pixels[off + 2] = b;
            pixels[off + 3] = 255;
        }
    }
    pixels
}

fn assert_quadrant_colors(frame: &DecodedRgbFrame, label: &str) {
    let w = frame.width;
    let h = frame.height;
    let tl = frame.region_mean_rgb(w / 10, h / 10, w * 4 / 10, h * 4 / 10);
    let tr = frame.region_mean_rgb(w * 6 / 10, h / 10, w * 9 / 10, h * 4 / 10);
    let bl = frame.region_mean_rgb(w / 10, h * 6 / 10, w * 4 / 10, h * 9 / 10);
    let br = frame.region_mean_rgb(w * 6 / 10, h * 6 / 10, w * 9 / 10, h * 9 / 10);

    eprintln!(
        "[{label}] decoded {w}x{h} quadrant RGB means: TL(Red)={tl:.1?} TR(Green)={tr:.1?} BL(Blue)={bl:.1?} BR(Yellow)={br:.1?}",
    );

    assert!(
        tl[0] > 180.0 && tl[1] < 85.0 && tl[2] < 85.0,
        "[{label}] 左上红象限颜色偏差过大: {tl:?}"
    );
    assert!(
        tr[1] > 175.0 && tr[0] < 85.0 && tr[2] < 95.0,
        "[{label}] 右上绿象限颜色偏差过大: {tr:?}"
    );
    assert!(
        bl[2] > 180.0 && bl[0] < 85.0 && bl[1] < 110.0,
        "[{label}] 左下蓝象限颜色偏差过大: {bl:?}"
    );
    assert!(
        br[0] > 180.0 && br[1] > 175.0 && br[2] < 95.0,
        "[{label}] 右下黄象限颜色偏差过大: {br:?}"
    );
}

fn fixed_cstr<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (i, b) in s.bytes().take(N.saturating_sub(1)).enumerate() {
        buf[i] = b as c_char;
    }
    buf
}

fn identity_xr_pose() -> Posef {
    Posef {
        orientation: Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: Vector3f {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

fn infer_target_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    for anc in exe.ancestors() {
        if anc
            .file_name()
            .is_some_and(|n| n == "debug" || n == "release")
        {
            return anc.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn locate_or_build_cdylib() -> PathBuf {
    let exe = std::env::current_exe().expect("无法获取当前测试可执行文件路径");
    let find_existing = || -> Vec<(SystemTime, PathBuf)> {
        let mut out = Vec::new();
        let mut roots: Vec<PathBuf> = exe.ancestors().skip(1).map(Path::to_path_buf).collect();
        if let Some(tdir) = infer_target_dir_from_exe(&exe) {
            roots.push(tdir.join("debug"));
            roots.push(tdir.join("release"));
        }
        for root in roots {
            let direct = root.join("libopenxr_pico.so");
            if direct.is_file()
                && let Ok(meta) = fs::metadata(&direct)
                && let Ok(mt) = meta.modified()
            {
                out.push((mt, direct));
            }
            if let Ok(entries) = fs::read_dir(root.join("deps")) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_file()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("libopenxr_pico") && n.ends_with(".so"))
                        && let Ok(meta) = fs::metadata(&p)
                        && let Ok(mt) = meta.modified()
                    {
                        out.push((mt, p));
                    }
                }
            }
        }
        out
    };

    let mut candidates = find_existing();
    if candidates.is_empty() {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "-p", "pico-openxr", "--lib", "--locked"]);
        if std::env::var_os("CARGO_TARGET_DIR").is_none()
            && let Some(tdir) = infer_target_dir_from_exe(&exe)
        {
            cmd.arg("--target-dir").arg(tdir);
        }
        let status = cmd.status().expect("构建 pico-openxr cdylib 失败");
        assert!(status.success(), "构建 pico-openxr cdylib 返回非零状态");
        candidates = find_existing();
    }
    candidates
        .into_iter()
        .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
        .map(|(_, p)| p)
        .expect("未找到编译产出的 libopenxr_pico.so")
}

fn count_fds_matching(needle: &str) -> usize {
    fs::read_dir("/proc/self/fd")
        .expect("读取 /proc/self/fd 失败")
        .flatten()
        .filter(|entry| {
            fs::read_link(entry.path())
                .ok()
                .is_some_and(|target| target.to_string_lossy().contains(needle))
        })
        .count()
}

fn assert_non_blank_desktop_frame(frame: &DecodedRgbFrame, label: &str) {
    let pixel_count = (frame.width as usize) * (frame.height as usize);
    assert!(pixel_count > 0 && frame.rgb24.len() == pixel_count * 3);
    let mut sum = [0u64; 3];
    let mut min_luma = 255u8;
    let mut max_luma = 0u8;
    let mut non_zero_pixels = 0usize;
    for chunk in frame.rgb24.as_chunks::<3>().0 {
        sum[0] += u64::from(chunk[0]);
        sum[1] += u64::from(chunk[1]);
        sum[2] += u64::from(chunk[2]);
        let luma = ((u16::from(chunk[0]) * 54
            + u16::from(chunk[1]) * 183
            + u16::from(chunk[2]) * 19)
            >> 8) as u8;
        min_luma = min_luma.min(luma);
        max_luma = max_luma.max(luma);
        if chunk[0] > 4 || chunk[1] > 4 || chunk[2] > 4 {
            non_zero_pixels += 1;
        }
    }
    let mean = [
        sum[0] as f64 / pixel_count as f64,
        sum[1] as f64 / pixel_count as f64,
        sum[2] as f64 / pixel_count as f64,
    ];
    eprintln!(
        "[{label}] decoded {}x{} desktop frame: mean_rgb={mean:.1?} luma_range=[{min_luma}..{max_luma}] non_black={non_zero_pixels}/{pixel_count}",
        frame.width, frame.height
    );
    assert!(
        non_zero_pixels > pixel_count / 50 && max_luma > 10,
        "[{label}] 桌面解码画面疑似全黑/无效: mean={mean:?}, luma=[{min_luma}..{max_luma}], non_black={non_zero_pixels}"
    );
}

// =============================================================================
// 测试 1：真实物理显示器探测 + NVENC 真实硬件 GUID 探测 + 可插拔后端占位边界
// =============================================================================

#[test]
fn real_host_physical_display_and_nvenc_guid_probe() {
    let displays = probe_physical_displays();
    assert!(!displays.is_empty(), "物理显示器探测不应返回空列表");
    for d in &displays {
        let wire = d.to_wire_display_info();
        let cur = wire
            .current_resolution
            .as_ref()
            .expect("current_resolution 不应为空");
        assert!(
            (cur.scale - 1.0).abs() < f64::EPSILON,
            "按阶段 1 实证线缆规范 current_resolution.scale 必须恒为 1.0，实际={}",
            cur.scale
        );
        assert!(cur.width >= 640.0 && cur.height >= 480.0);
        assert!(!wire.resolution_list.is_empty());

        for r in &wire.resolution_list {
            assert!(
                (r.scale - 1.0).abs() < f64::EPSILON,
                "resolution_list 中所有项 scale 必须恒为 1.0，实际={}",
                r.scale
            );
        }
        for pair in wire.resolution_list.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            let (aw, ah) = (a.width as u32, a.height as u32);
            let (bw, bh) = (b.width as u32, b.height as u32);
            assert_ne!((aw, ah), (bw, bh), "线缆模式列表存在重复分辨率: {a:?}");
            let key_a = (u64::from(aw) * u64::from(ah), aw, ah);
            let key_b = (u64::from(bw) * u64::from(bh), bw, bh);
            assert!(
                key_a >= key_b,
                "线缆模式列表未降序排列: {a:?} 排在 {b:?} 之前"
            );
        }
        eprintln!(
            "[physical_display] id={} name={} connector={} current={}x{}@{}Hz modes_count={} top3={:?}",
            d.display_id,
            d.display_name,
            d.connector_name,
            d.native_width,
            d.native_height,
            d.refresh_hz,
            d.modes.len(),
            &d.modes[..d.modes.len().min(3)]
        );
    }

    let caps = probe_host_capabilities();
    eprintln!(
        "[capabilities] backends={:?} codecs={:?} dma_buf={} opaque_fd={} sync_fd={} wl_image_copy={} wl_wlr_screencopy={} portal_sc={}",
        caps.video_and_memory.available_encoder_backends,
        caps.video_and_memory.supported_codecs,
        caps.video_and_memory.vulkan_external_memory_dma_buf,
        caps.video_and_memory.vulkan_external_memory_opaque_fd,
        caps.video_and_memory.vulkan_external_semaphore_fd,
        caps.desktop_portal.wayland_image_copy_capture,
        caps.desktop_portal.wayland_wlr_screencopy,
        caps.desktop_portal.screencast_monitor_source,
    );

    // 核验 P2-1：若探测出 Vulkan Video 编码后端，其上报的编码 Profile 与 VulkanVideoBackend::new 真实可用能力一致
    if caps
        .video_and_memory
        .available_encoder_backends
        .contains(&VideoEncoderBackendKind::VulkanVideo)
        && let Ok(ctx) = VulkanGpuContext::new_default()
        && ctx.video_encode_queue_family().is_some()
    {
        for (cap, profile) in [
            (VideoCodecCapability::H264, VideoCodecProfile::H264),
            (VideoCodecCapability::Hevc, VideoCodecProfile::Hevc8Bit),
            (
                VideoCodecCapability::Hevc10Bit,
                VideoCodecProfile::Hevc10Bit,
            ),
        ] {
            if caps.video_and_memory.supported_codecs.contains(&cap) {
                let test_cfg = VideoEncoderConfig::new(profile, 256, 256, 60, 4_000_000);
                assert!(
                    VulkanVideoBackend::new(ctx.clone(), test_cfg).is_ok(),
                    "HostCapabilities 上报了 Vulkan Video {cap:?}，但 VulkanVideoBackend::new 初始化失败"
                );
            }
        }
    }
}

// =============================================================================
// 测试 2：跨厂商 3 槽 Swapchain DRM Modifier DMA-BUF 优先 + 多图层/MSAA OpaqueFD 回退
// =============================================================================

#[test]
fn real_gpu_swapchain_dmabuf_and_opaque_fd_fallback() {
    let _gpu_guard = GPU_E2E_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过真实 Swapchain 分配验证");
        return;
    };

    let sc1 = ctx
        .allocate_swapchain(
            512,
            512,
            vk::Format::R8G8B8A8_SRGB.as_raw() as u32,
            1,
            1,
            0x10,
            3,
        )
        .expect("单采样单图层 3 槽 Swapchain 分配应成功");
    assert_eq!(sc1.slots().len(), 3);
    let fds1 = sc1.dup_client_fds().expect("dup_client_fds 应成功");
    assert_eq!(fds1.len(), 3);
    if ctx.supports_dma_buf_modifier() {
        assert!(
            matches!(sc1.export_kind, SwapchainExportKind::DmaBuf { .. }),
            "支持 DRM Modifier 的设备在 sample_count=1,array_size=1 时应优先走 DmaBuf: {:?}",
            sc1.export_kind
        );
        assert!(
            sc1.slots()
                .iter()
                .all(|s| s.desc.drm_format_modifier.is_some()),
            "DMA-BUF 槽位应携带 drm_format_modifier 元数据"
        );
    }
    eprintln!(
        "[swapchain_dmabuf] uuid={:02x?} export_kind={:?} pitch={} size={}",
        ctx.device_uuid(),
        sc1.export_kind,
        sc1.slots()[0].desc.row_pitch,
        sc1.slots()[0].desc.memory_size
    );

    let sc2 = ctx
        .allocate_swapchain(
            512,
            512,
            vk::Format::R8G8B8A8_SRGB.as_raw() as u32,
            2,
            1,
            0x10,
            3,
        )
        .expect("多图层 3 槽 Swapchain 应自动回退 OpaqueFd 分配成功");
    assert_eq!(sc2.slots().len(), 3);
    assert_eq!(sc2.export_kind, SwapchainExportKind::OpaqueFd);
    assert!(
        sc2.slots()
            .iter()
            .all(|s| s.desc.drm_format_modifier.is_none())
    );

    let sc3 = ctx
        .allocate_swapchain(
            512,
            512,
            vk::Format::R8G8B8A8_SRGB.as_raw() as u32,
            1,
            4,
            0x10,
            3,
        )
        .expect("MSAA 3 槽 Swapchain 应自动回退 OpaqueFd 分配成功");
    assert_eq!(sc3.export_kind, SwapchainExportKind::OpaqueFd);
    eprintln!(
        "[swapchain_fallback] multilayer={:?} size={}, msaa4={:?} size={}",
        sc2.export_kind,
        sc2.slots()[0].desc.memory_size,
        sc3.export_kind,
        sc3.slots()[0].desc.memory_size
    );
}

// =============================================================================
// 测试 3：FramePreprocessPass + VulkanVideoBackend（H.264 / HEVC 8 / HEVC 10）+ 热 IDR/调码率/重建
// =============================================================================

#[test]
fn real_gpu_preprocess_and_vulkan_video_encode_h264_hevc8_hevc10_ffmpeg_verify() {
    let _gpu_guard = GPU_E2E_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if ctx.video_encode_queue_family().is_none() {
        eprintln!("[skip] 当前物理设备缺少 Vulkan Video 编码队列族");
        return;
    }
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg，跳过解码校验");
        return;
    }

    let src_w = 640u32;
    let src_h = 360u32;
    let dst_w = 512u32;
    let dst_h = 288u32;

    let profiles = [
        (VideoCodecProfile::H264, "H.264-8bit-NV12"),
        (VideoCodecProfile::Hevc8Bit, "HEVC-8bit-NV12"),
        (VideoCodecProfile::Hevc10Bit, "HEVC-10bit-P010"),
    ];

    for (profile, label) in profiles {
        let mut cfg = VideoEncoderConfig::new(profile, dst_w, dst_h, 60, 6_000_000);
        cfg.gop_size = 30;

        let mut encoder = VulkanVideoBackend::new(ctx.clone(), cfg)
            .unwrap_or_else(|e| panic!("[{label}] 创建 VulkanVideoBackend 失败: {e}"));
        let mut preprocess =
            FramePreprocessPass::new(ctx.clone(), dst_w, dst_h, profile.required_input_format())
                .unwrap_or_else(|e| panic!("[{label}] 创建 FramePreprocessPass 失败: {e}"));
        let mut sink = LocalBitstreamVerifierSink::new();

        for frame_idx in 0..6u32 {
            if frame_idx == 3 {
                encoder
                    .update_bitrate(8_000_000)
                    .unwrap_or_else(|e| panic!("[{label}] update_bitrate 失败: {e}"));
                encoder.request_idr();
            }

            let rgba = build_four_quadrant_rgba(src_w, src_h, frame_idx);
            let uploaded = preprocess
                .upload_cpu_pixels(&rgba, src_w, src_h, src_w * 4, vk::Format::R8G8B8A8_UNORM)
                .unwrap_or_else(|e| panic!("[{label}] 上传测试纹理失败: {e}"));
            let copy_target = encoder.prepare_input_target();
            let mut released = false;
            preprocess
                .process_frame(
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
                    None,
                    Some(copy_target),
                    || {
                        released = true;
                    },
                )
                .unwrap_or_else(|e| panic!("[{label}] FramePreprocessPass 执行失败: {e}"));
            assert!(released, "[{label}] GPU 读取完成后必须触发上游槽位释放回调");

            let pkt = encoder
                .encode_prepared_frame(i64::from(frame_idx) * 16_666_667)
                .unwrap_or_else(|e| panic!("[{label}] 第 {frame_idx} 帧编码失败: {e}"));
            if frame_idx == 0 || frame_idx == 3 {
                assert!(
                    pkt.is_keyframe,
                    "[{label}] 第 {frame_idx} 帧应为 IDR 关键帧"
                );
            }
            assert!(!pkt.annex_b_data.is_empty());
            sink.push(pkt);
        }

        assert_eq!(sink.packet_count(), 6);
        assert_eq!(sink.keyframe_count(), 2);

        let decoded = sink
            .verify_with_ffmpeg()
            .unwrap_or_else(|e| panic!("[{label}] ffmpeg 解码校验失败: {e}"));
        eprintln!(
            "[{label}] tuning={:?} ql={:?} direct_storage={} encoded={} pkts ({} bytes), ffmpeg decoded={} frames, {}x{}, pix_fmt={} range={}",
            encoder.active_tuning_mode(),
            encoder.active_quality_level(),
            encoder.direct_storage_write_enabled(),
            sink.packet_count(),
            sink.total_bytes(),
            decoded.frames.len(),
            decoded.decoded_width,
            decoded.decoded_height,
            decoded.decoded_pix_fmt,
            decoded.decoded_color_range,
        );

        assert_eq!(decoded.frames.len(), 6);
        assert_eq!(decoded.decoded_width, dst_w);
        assert_eq!(decoded.decoded_height, dst_h);
        if profile.is_10bit() {
            assert!(decoded.decoded_pix_fmt.contains("10"));
        } else {
            assert!(!decoded.decoded_pix_fmt.contains("10"));
        }

        assert_quadrant_colors(&decoded.frames[0], &format!("{label}-f0"));
        assert_quadrant_colors(&decoded.frames[2], &format!("{label}-f2"));
        assert_quadrant_colors(&decoded.frames[5], &format!("{label}-f5"));

        // 验证动态重建输出分辨率
        let new_w = 640u32;
        let new_h = 360u32;
        preprocess
            .reconfigure(new_w, new_h, profile.required_input_format())
            .unwrap();
        encoder
            .reconfigure(new_w, new_h, encoder.config().fps)
            .unwrap();
        let mut sink_resized = LocalBitstreamVerifierSink::new();
        for frame_idx in 0..3u32 {
            let rgba = build_four_quadrant_rgba(src_w, src_h, frame_idx + 10);
            let uploaded = preprocess
                .upload_cpu_pixels(&rgba, src_w, src_h, src_w * 4, vk::Format::R8G8B8A8_UNORM)
                .unwrap();
            let copy_target = encoder.prepare_input_target();
            preprocess
                .process_frame(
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
                    None,
                    Some(copy_target),
                    || {},
                )
                .unwrap();
            let pkt = encoder
                .encode_prepared_frame(i64::from(frame_idx) * 16_666_667)
                .unwrap();
            sink_resized.push(pkt);
        }
        let decoded_resized = sink_resized.verify_with_ffmpeg().unwrap();
        assert_eq!(decoded_resized.frames.len(), 3);
        assert_eq!(decoded_resized.decoded_width, new_w);
        assert_eq!(decoded_resized.decoded_height, new_h);
        assert_quadrant_colors(&decoded_resized.frames[0], &format!("{label}-resized-f0"));
    }

    // 额外验证单次 Compute Dispatch 双目 SBS 左右眼拼接（左眼红 + 右眼蓝 -> 512x256 H.264 -> ffmpeg 逐像素均值校验）
    let eye_w = 256u32;
    let eye_h = 256u32;
    let sbs_w = 512u32;
    let sbs_h = 256u32;
    let mut left_rgba = vec![0u8; (eye_w * eye_h * 4) as usize];
    let mut right_rgba = vec![0u8; (eye_w * eye_h * 4) as usize];
    for px in left_rgba.as_chunks_mut::<4>().0 {
        *px = [235, 30, 30, 255];
    }
    for px in right_rgba.as_chunks_mut::<4>().0 {
        *px = [30, 60, 235, 255];
    }
    let mut sbs_pre = FramePreprocessPass::new(
        ctx.clone(),
        sbs_w,
        sbs_h,
        VideoCodecProfile::H264.required_input_format(),
    )
    .unwrap();
    let mut sbs_enc = VulkanVideoBackend::new(
        ctx.clone(),
        VideoEncoderConfig::new(VideoCodecProfile::H264, sbs_w, sbs_h, 60, 6_000_000),
    )
    .unwrap();
    let up_left = sbs_pre
        .upload_cpu_pixels(
            &left_rgba,
            eye_w,
            eye_h,
            eye_w * 4,
            vk::Format::R8G8B8A8_UNORM,
        )
        .unwrap();
    let up_right = sbs_pre
        .upload_cpu_pixels(
            &right_rgba,
            eye_w,
            eye_h,
            eye_w * 4,
            vk::Format::R8G8B8A8_UNORM,
        )
        .unwrap();
    let target = sbs_enc.prepare_input_target();
    sbs_pre
        .process_frame(
            &PreprocessInputSource::StereoSbs {
                left: PreprocessTextureViewDesc {
                    image: up_left.image,
                    cached_view: Some(up_left.view),
                    format: up_left.format,
                    array_layer: 0,
                    src_rect: PreprocessSourceRect::FULL,
                    current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                },
                right: PreprocessTextureViewDesc {
                    image: up_right.image,
                    cached_view: Some(up_right.view),
                    format: up_right.format,
                    array_layer: 0,
                    src_rect: PreprocessSourceRect::FULL,
                    current_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                },
                swap_rb: false,
                flip_y: false,
            },
            None,
            Some(target),
            || {},
        )
        .unwrap();
    let sbs_pkt = sbs_enc.encode_prepared_frame(0).unwrap();
    let mut sbs_sink = LocalBitstreamVerifierSink::new();
    sbs_sink.push(sbs_pkt);
    let sbs_dec = sbs_sink.verify_with_ffmpeg().unwrap();
    assert_eq!(
        (sbs_dec.decoded_width, sbs_dec.decoded_height),
        (sbs_w, sbs_h)
    );
    let left_mean = sbs_dec.frames[0].region_mean_rgb(32, 32, 224, 224);
    let right_mean = sbs_dec.frames[0].region_mean_rgb(288, 32, 480, 224);
    eprintln!("[StereoSbs-512x256] left_eye(Red)={left_mean:.1?} right_eye(Blue)={right_mean:.1?}");
    assert!(left_mean[0] > 180.0 && left_mean[2] < 85.0);
    assert!(right_mean[2] > 180.0 && right_mean[0] < 85.0);
}

// =============================================================================
// 测试 4：真实 Vulkan OpenXR 客户端 (`libopenxr_pico.so`) -> 异步 `VkQueue SYNC_FD`
//         经 `SCM_RIGHTS` 发往隔离 `pico-agent` -> GPU 预处理 + `Deferred` 回收 ->
//         VulkanVideoBackend (H.264 / HEVC-8 / HEVC-10) -> `ffmpeg` 逐帧解码校验
// =============================================================================

struct ClientVkUploadRig {
    device: ash::Device,
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    cmd_bufs: Vec<vk::CommandBuffer>,
    staging_bufs: Vec<vk::Buffer>,
    staging_mems: Vec<vk::DeviceMemory>,
    cursor: usize,
    width: u32,
    height: u32,
}

impl ClientVkUploadRig {
    #[allow(clippy::too_many_arguments)]
    fn new(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        device: ash::Device,
        queue_family: u32,
        queue: vk::Queue,
        width: u32,
        height: u32,
        ring_len: usize,
    ) -> Self {
        let mem_props = unsafe { instance.get_physical_device_memory_properties(phys) };
        let pool_ci = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let cmd_pool = unsafe { device.create_command_pool(&pool_ci, None) }
            .expect("client vkCreateCommandPool 失败");
        let alloc_ci = vk::CommandBufferAllocateInfo::default()
            .command_pool(cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(ring_len as u32);
        let cmd_bufs = unsafe { device.allocate_command_buffers(&alloc_ci) }
            .expect("client vkAllocateCommandBuffers 失败");

        let byte_size = u64::from(width) * u64::from(height) * 4;
        let mut staging_bufs = Vec::with_capacity(ring_len);
        let mut staging_mems = Vec::with_capacity(ring_len);
        for _ in 0..ring_len {
            let buf_ci = vk::BufferCreateInfo::default()
                .size(byte_size)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let buf = unsafe { device.create_buffer(&buf_ci, None) }.unwrap();
            let reqs = unsafe { device.get_buffer_memory_requirements(buf) };
            let mem_idx = (0..mem_props.memory_type_count)
                .find(|&i| {
                    (reqs.memory_type_bits & (1u32 << i)) != 0
                        && mem_props.memory_types[i as usize].property_flags.contains(
                            vk::MemoryPropertyFlags::HOST_VISIBLE
                                | vk::MemoryPropertyFlags::HOST_COHERENT,
                        )
                })
                .expect("未找到 HOST_VISIBLE 显存类型");
            let ai = vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(mem_idx);
            let mem = unsafe { device.allocate_memory(&ai, None) }.unwrap();
            unsafe { device.bind_buffer_memory(buf, mem, 0) }.unwrap();
            staging_bufs.push(buf);
            staging_mems.push(mem);
        }

        Self {
            device,
            queue,
            cmd_pool,
            cmd_bufs,
            staging_bufs,
            staging_mems,
            cursor: 0,
            width,
            height,
        }
    }

    /// 异步向客户端导入的 OpenXR Swapchain 图像提交四象限校验图渲染（绝不调用 `vkQueueWaitIdle`）。
    fn submit_async_pattern_render(&mut self, dst_image: vk::Image, rgba: &[u8]) {
        let idx = self.cursor % self.cmd_bufs.len();
        self.cursor += 1;
        let cb = self.cmd_bufs[idx];
        let buf = self.staging_bufs[idx];
        let mem = self.staging_mems[idx];

        unsafe {
            let mapped = self
                .device
                .map_memory(mem, 0, rgba.len() as u64, vk::MemoryMapFlags::empty())
                .unwrap();
            ptr::copy_nonoverlapping(rgba.as_ptr(), mapped.cast::<u8>(), rgba.len());
            self.device.unmap_memory(mem);

            self.device
                .reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())
                .unwrap();
            self.device
                .begin_command_buffer(
                    cb,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .unwrap();

            let to_dst = [vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(dst_image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)];
            self.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_dst,
            );

            let region = [vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(0)
                .buffer_image_height(0)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_offset(vk::Offset3D::default())
                .image_extent(vk::Extent3D {
                    width: self.width,
                    height: self.height,
                    depth: 1,
                })];
            self.device.cmd_copy_buffer_to_image(
                cb,
                buf,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );

            let to_general = [vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(dst_image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ)];
            self.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_general,
            );
            self.device.end_command_buffer(cb).unwrap();

            let cbs = [cb];
            let submit = [vk::SubmitInfo::default().command_buffers(&cbs)];
            self.device
                .queue_submit(self.queue, &submit, vk::Fence::null())
                .expect("客户端异步提交渲染命令失败");
        }
    }
}

impl Drop for ClientVkUploadRig {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.queue_wait_idle(self.queue);
            for (&b, &m) in self.staging_bufs.iter().zip(self.staging_mems.iter()) {
                self.device.destroy_buffer(b, None);
                self.device.free_memory(m, None);
            }
            self.device.destroy_command_pool(self.cmd_pool, None);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_vulkan_openxr_zero_copy_sync_fd_h264_hevc8_hevc10_e2e() {
    let _gpu_guard = GPU_E2E_LOCK.lock().await;
    let Ok(server_probe_ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过真实 OpenXR 零拷贝端到端测试");
        return;
    };
    if server_probe_ctx.video_encode_queue_family().is_none()
        || !server_probe_ctx.supports_sync_fd_semaphore()
    {
        eprintln!("[skip] 当前 GPU 缺少 Vulkan Video 编码队列族或 SYNC_FD 扩展");
        return;
    }
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg，跳过解码校验");
        return;
    }
    drop(server_probe_ctx);

    let dmabuf_fds_before = count_fds_matching("dmabuf");
    let sync_fds_before = count_fds_matching("sync_file");

    let cdylib_path = locate_or_build_cdylib();
    let temp = tempfile::tempdir().expect("创建隔离 TempDir 失败");
    let runtime_paths = RuntimePaths::from_dir(temp.path().join("pico-rs"));

    let (frame_tx, mut frame_rx) = mpsc::channel(32);
    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(temp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        env: Vec::new(),
    };
    cfg.swapchain_alloc_mode = SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 };
    cfg.frame_consume_mode = FrameConsumeMode::Deferred;
    cfg.audio_backend = Some(Box::new(NullAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
    cfg.tray_backend = Some(Box::new(NullTrayBackend));
    cfg.openxr_frame_tx = Some(frame_tx);
    cfg.shm_name = format!("pico-m2a-oxr-e2e-{}", std::process::id());

    let agent = start_agent_runtime(cfg)
        .await
        .expect("启动隔离 pico-agent 运行时失败");
    let control_tx = agent.control_tx.clone();

    let src_w = 640u32;
    let src_h = 360u32;
    let dst_w = 512u32;
    let dst_h = 288u32;
    let frames_per_codec = 5u32; // 超过 3 槽 Swapchain，实证 Deferred 回收复用零卡死

    let profiles = [
        (VideoCodecProfile::H264, "OpenXR-H.264-8bit"),
        (VideoCodecProfile::Hevc8Bit, "OpenXR-HEVC-8bit"),
        (VideoCodecProfile::Hevc10Bit, "OpenXR-HEVC-10bit"),
    ];
    let total_expected_frames = frames_per_codec as usize * profiles.len();

    let (all_consumed_tx, all_consumed_rx) = oneshot::channel::<()>();

    // 启动服务端 GPU 预处理 + 三种编码器消费任务（收到帧 -> 等 SYNC_FD -> GPU 读完触发 Deferred 回收 -> 硬编）
    let consumer_control_tx = control_tx.clone();
    let consumer_handle = tokio::task::spawn_blocking(move || {
        let mut results: Vec<(
            VideoCodecProfile,
            &'static str,
            LocalBitstreamVerifierSink,
            usize,
        )> = Vec::new();
        let mut deferred_released_total = 0usize;
        let mut sync_fd_received_total = 0usize;

        let mut active_codec_idx = 0usize;
        let mut active_codec_frames = 0u32;
        let mut preprocess_opt: Option<FramePreprocessPass> = None;
        let mut encoder_opt: Option<VulkanVideoBackend> = None;
        let mut sink = LocalBitstreamVerifierSink::new();

        for global_idx in 0..total_expected_frames {
            let submitted = frame_rx
                .blocking_recv()
                .unwrap_or_else(|| panic!("服务端未收到第 {global_idx} 帧 OpenXR 帧"));
            assert!(
                submitted.sync_fd.is_some(),
                "真实 Vulkan 客户端 xrEndFrame 必须经 SCM_RIGHTS 传入有效 SYNC_FD"
            );
            sync_fd_received_total += 1;

            let (sc_id, slot_idx, sc_images) = submitted
                .vulkan_slots
                .first()
                .expect("服务端必须持有真实 VulkanSwapchainImages 槽位");
            let slot_img = sc_images.slot_image(*slot_idx).expect("slot_index 越界");
            let server_ctx = sc_images.context().clone();
            let (profile, label) = profiles[active_codec_idx];

            if preprocess_opt.is_none() {
                preprocess_opt = Some(
                    FramePreprocessPass::new(
                        server_ctx.clone(),
                        dst_w,
                        dst_h,
                        profile.required_input_format(),
                    )
                    .expect("创建服务端 FramePreprocessPass 失败"),
                );
                let mut ecfg = VideoEncoderConfig::new(profile, dst_w, dst_h, 60, 6_000_000);
                ecfg.gop_size = 30;
                encoder_opt = Some(
                    VulkanVideoBackend::new(server_ctx.clone(), ecfg)
                        .expect("创建服务端 VulkanVideoBackend 失败"),
                );
            }

            let preprocess = preprocess_opt.as_mut().unwrap();
            let encoder = encoder_opt.as_mut().unwrap();
            let copy_target = encoder.prepare_input_target();

            let sess_id = submitted.session_id;
            let sc_id = *sc_id;
            let slot_idx = *slot_idx;
            let tx_rel = consumer_control_tx.clone();
            let mut callback_ran = false;

            preprocess
                .process_frame(
                    &PreprocessInputSource::Single {
                        source: PreprocessTextureViewDesc {
                            image: slot_img,
                            cached_view: sc_images.slot_image_view(slot_idx, 0),
                            format: vk::Format::from_raw(sc_images.format as i32),
                            array_layer: 0,
                            src_rect: PreprocessSourceRect::FULL,
                            current_layout: vk::ImageLayout::GENERAL,
                        },
                        swap_rb: false,
                        flip_y: false,
                    },
                    submitted.sync_fd,
                    Some(copy_target),
                    || {
                        // GPU 读取源图完成后立刻通知 DaemonCore 归还 Swapchain 槽位为 Free
                        let (r_tx, r_rx) = oneshot::channel();
                        tx_rel
                            .blocking_send(RuntimeControlCommand::CompleteOpenXrConsume {
                                session_id: sess_id,
                                swapchain_id: sc_id,
                                slot_index: slot_idx,
                                reply: r_tx,
                            })
                            .expect("发送 CompleteOpenXrConsume 失败");
                        r_rx.blocking_recv()
                            .expect("等待 CompleteOpenXrConsume 应答失败")
                            .expect("CompleteOpenXrConsume 归还槽位失败");
                        callback_ran = true;
                    },
                )
                .unwrap_or_else(|e| panic!("[{label}] GPU 预处理等待 SYNC_FD 失败: {e}"));
            assert!(callback_ran);
            deferred_released_total += 1;

            let pkt = encoder
                .encode_prepared_frame(submitted.display_time.as_ns())
                .unwrap_or_else(|e| panic!("[{label}] VulkanVideoBackend 编码失败: {e}"));
            sink.push(pkt);

            active_codec_frames += 1;
            if active_codec_frames == frames_per_codec {
                results.push((
                    profile,
                    label,
                    std::mem::take(&mut sink),
                    active_codec_frames as usize,
                ));
                preprocess_opt = None;
                encoder_opt = None;
                active_codec_idx += 1;
                active_codec_frames = 0;
            }
        }

        let _ = all_consumed_tx.send(());
        (results, sync_fd_received_total, deferred_released_total)
    });

    // 在客户端阻塞线程加载真实 libopenxr_pico.so 并用真实 Vulkan 客户端完成 XR_KHR_vulkan_enable2 渲染提交流
    let runtime_dir = runtime_paths.base_dir().to_path_buf();
    let client_handle = tokio::task::spawn_blocking(move || {
        let prev_rt = std::env::var_os(ENV_RUNTIME_DIR);
        let prev_sock = std::env::var_os("PICO_OPENXR_SOCKET");
        unsafe {
            std::env::remove_var("PICO_OPENXR_SOCKET");
            std::env::set_var(ENV_RUNTIME_DIR, &runtime_dir);
        }

        let lib = unsafe { libloading::Library::new(&cdylib_path) }
            .expect("加载真实 libopenxr_pico.so 失败");
        let negotiate: libloading::Symbol<'_, pfn::NegotiateLoaderRuntimeInterface> = unsafe {
            lib.get(b"xrNegotiateLoaderRuntimeInterface\0")
                .expect("缺少 xrNegotiateLoaderRuntimeInterface")
        };
        let loader_info = NegotiateLoaderInfo {
            struct_type: NegotiateLoaderInfo::TYPE,
            struct_version: NegotiateLoaderInfo::VERSION,
            struct_size: size_of::<NegotiateLoaderInfo>(),
            min_interface_version: 1,
            max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
            min_api_version: Version::new(1, 0, 0),
            max_api_version: Version::new(1, 1, 0xFFFF),
        };
        let mut rt_req = NegotiateRuntimeRequest {
            struct_type: NegotiateRuntimeRequest::TYPE,
            struct_version: NegotiateRuntimeRequest::VERSION,
            struct_size: size_of::<NegotiateRuntimeRequest>(),
            runtime_interface_version: 0,
            runtime_api_version: Version::new(0, 0, 0),
            get_instance_proc_addr: None,
        };
        assert_eq!(
            unsafe { negotiate(&raw const loader_info, &raw mut rt_req) },
            XrResult::SUCCESS
        );
        assert_eq!(rt_req.runtime_api_version, CURRENT_API_VERSION);
        let gipa = rt_req.get_instance_proc_addr.unwrap();

        let mut raw_create_inst: Option<pfn::VoidFunction> = None;
        assert_eq!(
            unsafe {
                gipa(
                    Instance::NULL,
                    c"xrCreateInstance".as_ptr(),
                    &raw mut raw_create_inst,
                )
            },
            XrResult::SUCCESS
        );
        let xr_create_instance: pfn::CreateInstance =
            unsafe { transmute(raw_create_inst.unwrap()) };

        let exts = [c"XR_KHR_vulkan_enable2".as_ptr()];
        let inst_ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: fixed_cstr::<128>("pico-m2a-gpu-e2e"),
                application_version: 1,
                engine_name: fixed_cstr::<128>("pico-rs"),
                engine_version: 2,
                api_version: Version::new(1, 0, 0),
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: exts.len() as u32,
            enabled_extension_names: exts.as_ptr(),
        };
        let mut xr_inst = Instance::NULL;
        assert_eq!(
            unsafe { xr_create_instance(&raw const inst_ci, &raw mut xr_inst) },
            XrResult::SUCCESS
        );

        let load = |name: &CStr| -> pfn::VoidFunction {
            let mut f: Option<pfn::VoidFunction> = None;
            assert_eq!(
                unsafe { gipa(xr_inst, name.as_ptr(), &raw mut f) },
                XrResult::SUCCESS,
                "加载 {name:?} 失败"
            );
            f.unwrap()
        };

        let xr_get_system: pfn::GetSystem = unsafe { transmute(load(c"xrGetSystem")) };
        let xr_get_vk_reqs2: pfn::GetVulkanGraphicsRequirements2KHR =
            unsafe { transmute(load(c"xrGetVulkanGraphicsRequirements2KHR")) };
        let xr_create_vk_inst: pfn::CreateVulkanInstanceKHR =
            unsafe { transmute(load(c"xrCreateVulkanInstanceKHR")) };
        let xr_get_vk_phys2: pfn::GetVulkanGraphicsDevice2KHR =
            unsafe { transmute(load(c"xrGetVulkanGraphicsDevice2KHR")) };
        let xr_create_vk_dev: pfn::CreateVulkanDeviceKHR =
            unsafe { transmute(load(c"xrCreateVulkanDeviceKHR")) };
        let xr_create_session: pfn::CreateSession = unsafe { transmute(load(c"xrCreateSession")) };
        let xr_begin_session: pfn::BeginSession = unsafe { transmute(load(c"xrBeginSession")) };
        let xr_create_ref_space: pfn::CreateReferenceSpace =
            unsafe { transmute(load(c"xrCreateReferenceSpace")) };
        let xr_create_swapchain: pfn::CreateSwapchain =
            unsafe { transmute(load(c"xrCreateSwapchain")) };
        let xr_enum_sc_imgs: pfn::EnumerateSwapchainImages =
            unsafe { transmute(load(c"xrEnumerateSwapchainImages")) };
        let xr_acquire_sc: pfn::AcquireSwapchainImage =
            unsafe { transmute(load(c"xrAcquireSwapchainImage")) };
        let xr_wait_sc: pfn::WaitSwapchainImage =
            unsafe { transmute(load(c"xrWaitSwapchainImage")) };
        let xr_release_sc: pfn::ReleaseSwapchainImage =
            unsafe { transmute(load(c"xrReleaseSwapchainImage")) };
        let xr_wait_frame: pfn::WaitFrame = unsafe { transmute(load(c"xrWaitFrame")) };
        let xr_begin_frame: pfn::BeginFrame = unsafe { transmute(load(c"xrBeginFrame")) };
        let xr_end_frame: pfn::EndFrame = unsafe { transmute(load(c"xrEndFrame")) };
        let xr_destroy_sc: pfn::DestroySwapchain =
            unsafe { transmute(load(c"xrDestroySwapchain")) };
        let xr_destroy_space: pfn::DestroySpace = unsafe { transmute(load(c"xrDestroySpace")) };
        let xr_destroy_session: pfn::DestroySession =
            unsafe { transmute(load(c"xrDestroySession")) };
        let xr_destroy_instance: pfn::DestroyInstance =
            unsafe { transmute(load(c"xrDestroyInstance")) };

        let mut sys_id = SystemId::NULL;
        let sys_info = SystemGetInfo {
            ty: SystemGetInfo::TYPE,
            next: ptr::null(),
            form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
        };
        assert_eq!(
            unsafe { xr_get_system(xr_inst, &raw const sys_info, &raw mut sys_id) },
            XrResult::SUCCESS
        );
        let mut vk_reqs = GraphicsRequirementsVulkanKHR {
            ty: GraphicsRequirementsVulkanKHR::TYPE,
            next: ptr::null_mut(),
            min_api_version_supported: Version::new(0, 0, 0),
            max_api_version_supported: Version::new(0, 0, 0),
        };
        assert_eq!(
            unsafe { xr_get_vk_reqs2(xr_inst, sys_id, &raw mut vk_reqs) },
            XrResult::SUCCESS
        );

        // 通过 XR_KHR_vulkan_enable2 让 libopenxr_pico.so 注入必需跨厂商外部显存/信号量扩展并创建真实 Vulkan 设备
        let entry = unsafe { ash::Entry::load() }.expect("客户端加载 Vulkan Loader 失败");
        let raw_gipa: VkGetInstanceProcAddr =
            unsafe { transmute(entry.static_fn().get_instance_proc_addr) };
        let vk_app = vk::ApplicationInfo::default()
            .application_name(c"pico-m2a-client")
            .engine_name(c"pico-rs")
            .api_version(vk::API_VERSION_1_2);
        let vk_inst_ci = vk::InstanceCreateInfo::default().application_info(&vk_app);
        let xr_vk_inst_ci = VulkanInstanceCreateInfoKHR {
            ty: VulkanInstanceCreateInfoKHR::TYPE,
            next: ptr::null(),
            system_id: sys_id,
            create_flags: openxr_sys::VulkanInstanceCreateFlagsKHR::EMPTY,
            pfn_get_instance_proc_addr: Some(raw_gipa),
            vulkan_create_info: (&raw const vk_inst_ci).cast::<VkInstanceCreateInfo>(),
            vulkan_allocator: ptr::null(),
        };
        let mut raw_vk_inst: VkInstance = ptr::null();
        let mut vk_rc: VkResult = 0;
        assert_eq!(
            unsafe {
                xr_create_vk_inst(
                    xr_inst,
                    &raw const xr_vk_inst_ci,
                    &raw mut raw_vk_inst,
                    &raw mut vk_rc,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(vk_rc, 0);
        let ash_inst = unsafe {
            ash::Instance::load(
                entry.static_fn(),
                vk::Instance::from_raw(raw_vk_inst as u64),
            )
        };

        let get_dev_info = VulkanGraphicsDeviceGetInfoKHR {
            ty: VulkanGraphicsDeviceGetInfoKHR::TYPE,
            next: ptr::null(),
            system_id: sys_id,
            vulkan_instance: raw_vk_inst,
        };
        let mut raw_vk_phys: VkPhysicalDevice = ptr::null();
        assert_eq!(
            unsafe { xr_get_vk_phys2(xr_inst, &raw const get_dev_info, &raw mut raw_vk_phys) },
            XrResult::SUCCESS
        );
        let ash_phys = vk::PhysicalDevice::from_raw(raw_vk_phys as u64);

        let q_props = unsafe { ash_inst.get_physical_device_queue_family_properties(ash_phys) };
        let qf_idx = q_props
            .iter()
            .position(|p| {
                p.queue_flags
                    .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::TRANSFER)
            })
            .expect("客户端 GPU 未找到图形队列族") as u32;
        let q_prio = [1.0f32];
        let q_cis = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qf_idx)
            .queue_priorities(&q_prio)];
        let vk_dev_ci = vk::DeviceCreateInfo::default().queue_create_infos(&q_cis);
        let xr_vk_dev_ci = VulkanDeviceCreateInfoKHR {
            ty: VulkanDeviceCreateInfoKHR::TYPE,
            next: ptr::null(),
            system_id: sys_id,
            create_flags: openxr_sys::VulkanDeviceCreateFlagsKHR::EMPTY,
            pfn_get_instance_proc_addr: Some(raw_gipa),
            vulkan_physical_device: raw_vk_phys,
            vulkan_create_info: (&raw const vk_dev_ci).cast::<VkDeviceCreateInfo>(),
            vulkan_allocator: ptr::null(),
        };
        let mut raw_vk_dev: VkDevice = ptr::null();
        assert_eq!(
            unsafe {
                xr_create_vk_dev(
                    xr_inst,
                    &raw const xr_vk_dev_ci,
                    &raw mut raw_vk_dev,
                    &raw mut vk_rc,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(vk_rc, 0);
        let ash_dev = unsafe {
            ash::Device::load(ash_inst.fp_v1_0(), vk::Device::from_raw(raw_vk_dev as u64))
        };
        let ash_queue = unsafe { ash_dev.get_device_queue(qf_idx, 0) };

        let gfx_binding = GraphicsBindingVulkanKHR {
            ty: GraphicsBindingVulkanKHR::TYPE,
            next: ptr::null(),
            instance: raw_vk_inst,
            physical_device: raw_vk_phys,
            device: raw_vk_dev,
            queue_family_index: qf_idx,
            queue_index: 0,
        };
        let sess_ci = SessionCreateInfo {
            ty: SessionCreateInfo::TYPE,
            next: (&raw const gfx_binding).cast::<c_void>(),
            create_flags: SessionCreateFlags::EMPTY,
            system_id: sys_id,
        };
        let mut sess = Session::NULL;
        assert_eq!(
            unsafe { xr_create_session(xr_inst, &raw const sess_ci, &raw mut sess) },
            XrResult::SUCCESS
        );

        let begin_info = SessionBeginInfo {
            ty: SessionBeginInfo::TYPE,
            next: ptr::null(),
            primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        };
        assert_eq!(
            unsafe { xr_begin_session(sess, &raw const begin_info) },
            XrResult::SUCCESS
        );

        let ref_ci = ReferenceSpaceCreateInfo {
            ty: ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: ReferenceSpaceType::LOCAL,
            pose_in_reference_space: identity_xr_pose(),
        };
        let mut local_space = Space::NULL;
        assert_eq!(
            unsafe { xr_create_ref_space(sess, &raw const ref_ci, &raw mut local_space) },
            XrResult::SUCCESS
        );

        // 创建 3 槽零拷贝 Swapchain（R8G8B8A8_UNORM，sample_count=1，array_size=1）
        let sc_ci = SwapchainCreateInfo {
            ty: SwapchainCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: SwapchainCreateFlags::EMPTY,
            usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT | SwapchainUsageFlags::TRANSFER_DST,
            format: vk::Format::R8G8B8A8_UNORM.as_raw() as i64,
            sample_count: 1,
            width: src_w,
            height: src_h,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        };
        let mut sc = Swapchain::NULL;
        assert_eq!(
            unsafe { xr_create_swapchain(sess, &raw const sc_ci, &raw mut sc) },
            XrResult::SUCCESS
        );

        let mut img_count = 0u32;
        assert_eq!(
            unsafe { xr_enum_sc_imgs(sc, 0, &raw mut img_count, ptr::null_mut()) },
            XrResult::SUCCESS
        );
        assert_eq!(img_count, 3, "服务端应下发 3 槽零拷贝 Vulkan Swapchain");
        let mut sc_imgs = vec![
            SwapchainImageVulkanKHR {
                ty: SwapchainImageVulkanKHR::TYPE,
                next: ptr::null_mut(),
                image: 0,
            };
            img_count as usize
        ];
        assert_eq!(
            unsafe {
                xr_enum_sc_imgs(
                    sc,
                    img_count,
                    &raw mut img_count,
                    sc_imgs.as_mut_ptr().cast::<SwapchainImageBaseHeader>(),
                )
            },
            XrResult::SUCCESS
        );
        assert!(sc_imgs.iter().all(|i| i.image != 0));

        let mut rig = ClientVkUploadRig::new(
            &ash_inst,
            ash_phys,
            ash_dev.clone(),
            qf_idx,
            ash_queue,
            src_w,
            src_h,
            4,
        );

        for frame_i in 0..total_expected_frames as u32 {
            let mut fstate = FrameState {
                ty: FrameState::TYPE,
                next: ptr::null_mut(),
                predicted_display_time: openxr_sys::Time::from_nanos(0),
                predicted_display_period: openxr_sys::Duration::from_nanos(0),
                should_render: openxr_sys::Bool32::from_raw(0),
            };
            let wait_info = FrameWaitInfo {
                ty: FrameWaitInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_wait_frame(sess, &raw const wait_info, &raw mut fstate) },
                XrResult::SUCCESS
            );
            let fbegin = FrameBeginInfo {
                ty: FrameBeginInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_begin_frame(sess, &raw const fbegin) },
                XrResult::SUCCESS
            );

            let mut slot_idx = 0u32;
            let acq_info = SwapchainImageAcquireInfo {
                ty: SwapchainImageAcquireInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_acquire_sc(sc, &raw const acq_info, &raw mut slot_idx) },
                XrResult::SUCCESS,
                "xrAcquireSwapchainImage 在槽位处于 InFlightConsumer 时应预约返回索引 (frame={frame_i})"
            );

            let wait_sc_info = SwapchainImageWaitInfo {
                ty: SwapchainImageWaitInfo::TYPE,
                next: ptr::null(),
                timeout: openxr_sys::Duration::from_nanos(5_000_000_000),
            };
            assert_eq!(
                unsafe { xr_wait_sc(sc, &raw const wait_sc_info) },
                XrResult::SUCCESS
            );

            // 在客户端真实 VkQueue 上异步写入四象限校验图（绝不 vkQueueWaitIdle！）
            let rgba = build_four_quadrant_rgba(src_w, src_h, frame_i);
            let vk_img = vk::Image::from_raw(sc_imgs[slot_idx as usize].image);
            rig.submit_async_pattern_render(vk_img, &rgba);

            let rel_info = SwapchainImageReleaseInfo {
                ty: SwapchainImageReleaseInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_release_sc(sc, &raw const rel_info) },
                XrResult::SUCCESS
            );

            let proj_views = [CompositionLayerProjectionView {
                ty: CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: identity_xr_pose(),
                fov: Fovf {
                    angle_left: -0.8,
                    angle_right: 0.8,
                    angle_up: 0.8,
                    angle_down: -0.8,
                },
                sub_image: SwapchainSubImage {
                    swapchain: sc,
                    image_rect: Rect2Di {
                        offset: Offset2Di { x: 0, y: 0 },
                        extent: Extent2Di {
                            width: src_w as i32,
                            height: src_h as i32,
                        },
                    },
                    image_array_index: 0,
                },
            }];
            let proj_layer = CompositionLayerProjection {
                ty: CompositionLayerProjection::TYPE,
                next: ptr::null(),
                layer_flags: CompositionLayerFlags::EMPTY,
                space: local_space,
                view_count: proj_views.len() as u32,
                views: proj_views.as_ptr(),
            };
            let layer_ptrs = [(&raw const proj_layer).cast::<CompositionLayerBaseHeader>()];
            let end_info = FrameEndInfo {
                ty: FrameEndInfo::TYPE,
                next: ptr::null(),
                display_time: fstate.predicted_display_time,
                environment_blend_mode: EnvironmentBlendMode::OPAQUE,
                layer_count: layer_ptrs.len() as u32,
                layers: layer_ptrs.as_ptr(),
            };
            assert_eq!(
                unsafe { xr_end_frame(sess, &raw const end_info) },
                XrResult::SUCCESS
            );
        }

        // 等待服务端消费线程完成全部帧的 GPU 读取与 Deferred 槽位归还，再销毁客户端 Swapchain 与 Session
        all_consumed_rx
            .blocking_recv()
            .expect("等待服务端完成全部帧消费失败");

        // 先销毁上传器和 OpenXR 资源
        drop(rig);
        assert_eq!(unsafe { xr_destroy_sc(sc) }, XrResult::SUCCESS);
        assert_eq!(unsafe { xr_destroy_space(local_space) }, XrResult::SUCCESS);
        assert_eq!(unsafe { xr_destroy_session(sess) }, XrResult::SUCCESS);
        assert_eq!(unsafe { xr_destroy_instance(xr_inst) }, XrResult::SUCCESS);

        unsafe {
            let _ = ash_dev.device_wait_idle();
            ash_dev.destroy_device(None);
            ash_inst.destroy_instance(None);
        }

        unsafe {
            match prev_rt {
                Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
                None => std::env::remove_var(ENV_RUNTIME_DIR),
            }
            if let Some(v) = prev_sock {
                std::env::set_var("PICO_OPENXR_SOCKET", v);
            }
        }
    });

    client_handle.await.expect("OpenXR 客户端线程异常");
    let (results, sync_fd_total, deferred_total) =
        consumer_handle.await.expect("服务端 GPU 编码消费线程异常");

    assert_eq!(sync_fd_total, total_expected_frames);
    assert_eq!(deferred_total, total_expected_frames);
    assert_eq!(results.len(), 3);

    for (profile, label, sink, expected_cnt) in results {
        let decoded = sink
            .verify_with_ffmpeg()
            .unwrap_or_else(|e| panic!("[{label}] ffmpeg 解码失败: {e}"));
        eprintln!(
            "[{label}] SYNC_FD->GPU->encode={} pkts ({} bytes), ffmpeg={} frames, {}x{}, pix_fmt={}",
            sink.packet_count(),
            sink.total_bytes(),
            decoded.frames.len(),
            decoded.decoded_width,
            decoded.decoded_height,
            decoded.decoded_pix_fmt
        );
        assert_eq!(decoded.frames.len(), expected_cnt);
        assert_eq!(decoded.decoded_width, dst_w);
        assert_eq!(decoded.decoded_height, dst_h);
        if profile.is_10bit() {
            assert!(decoded.decoded_pix_fmt.contains("10"));
        } else {
            assert!(!decoded.decoded_pix_fmt.contains("10"));
        }
        assert_quadrant_colors(&decoded.frames[0], &format!("{label}-f0"));
        assert_quadrant_colors(
            decoded.frames.last().unwrap(),
            &format!("{label}-f{}", expected_cnt - 1),
        );
    }

    // 确认服务端托管 OpenXR FD 已全部释放归零
    let (fd_tx, fd_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryHeldOpenXrFds(fd_tx))
        .await
        .unwrap();
    assert_eq!(fd_rx.await.unwrap(), 0, "服务端不应残留未释放的 OpenXR FD");

    agent.shutdown().await;

    let dmabuf_fds_after = count_fds_matching("dmabuf");
    let sync_fds_after = count_fds_matching("sync_file");
    eprintln!(
        "[openxr_zero_copy_e2e] FD audit after full client+agent shutdown: dmabuf {dmabuf_fds_before}->{dmabuf_fds_after}, sync_file {sync_fds_before}->{sync_fds_after}"
    );
    assert_eq!(
        dmabuf_fds_after, dmabuf_fds_before,
        "DMA-BUF FD 发生泄漏: before={dmabuf_fds_before}, after={dmabuf_fds_after}"
    );
    assert_eq!(
        sync_fds_after, sync_fds_before,
        "SYNC_FD (sync_file) 发生泄漏: before={sync_fds_before}, after={sync_fds_after}"
    );
}

// =============================================================================
// 测试 5：本机原生 Wayland `ext-image-copy-capture-v1` 零拷贝抓屏 + 缩放硬编 +
//         物理屏无损切分辨率（严禁改动宿主真实物理显示模式）+ `ffmpeg` 解码校验
// =============================================================================

#[test]
fn real_wayland_ext_image_copy_capture_lossless_resize_encode_e2e() {
    let _gpu_guard = GPU_E2E_LOCK.blocking_lock();
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        eprintln!("[skip] 未检测到 $WAYLAND_DISPLAY，跳过 Wayland 桌面采集端到端测试");
        return;
    }
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过 Wayland 零拷贝编码端到端测试");
        return;
    };
    if ctx.video_encode_queue_family().is_none() {
        eprintln!("[skip] 当前 GPU 缺少 Vulkan Video 编码队列族");
        return;
    }
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg，跳过解码校验");
        return;
    }

    let available_tiers = probe_wayland_capture_tiers_from_env();
    eprintln!("[wayland_capture] probed tiers={available_tiers:?}");
    if !available_tiers.contains(&DesktopCaptureTier::ExtImageCopyCapture) {
        eprintln!("[skip] 当前 Wayland 合成器未暴露 ext-image-copy-capture-v1");
        return;
    }

    // 1) 记录测试前真实宿主物理显示器状态，结束后严格核验全程未被篡改
    let before_displays = probe_physical_displays();
    assert!(!before_displays.is_empty());
    let primary_before = &before_displays[0];

    // 2) 自动选路打开 DesktopCaptureSource -> 必须命中 Tier 1 ext-image-copy-capture-v1 零拷贝
    let cap_cfg = DesktopCaptureConfig {
        connector_name: Some(primary_before.connector_name.clone()),
        strict_connector_match: false,
        paint_cursors: true,
        restore_token_path: None,
        slot_count: 2,
        cursor_observer: None,
    };
    let capture = DesktopCaptureSource::open_auto(ctx.clone(), &cap_cfg)
        .expect("自动选路打开原生 Wayland 桌面采集源失败");
    assert_eq!(
        capture.tier(),
        DesktopCaptureTier::ExtImageCopyCapture,
        "支持 ext-image-copy-capture-v1 的合成器必须第一优先命中 Tier 1"
    );

    let init_w = 1280u32;
    let init_h = 720u32;
    let preprocess = FramePreprocessPass::new(
        ctx.clone(),
        init_w,
        init_h,
        VideoCodecProfile::H264.required_input_format(),
    )
    .expect("创建桌面采集 FramePreprocessPass 失败");
    let encoder = VulkanVideoBackend::new(
        ctx.clone(),
        VideoEncoderConfig::new(VideoCodecProfile::H264, init_w, init_h, 60, 8_000_000),
    )
    .expect("创建桌面采集 VulkanVideoBackend 失败");
    let mut pipeline = DesktopStreamPipeline::new(capture, preprocess, Box::new(encoder));

    // 3) 抓取真实桌面帧并经 GPU 缩放编码至 1280x720 -> ffmpeg 解码核验
    let mut sink_initial = LocalBitstreamVerifierSink::new();
    let (meta1, pkt1) = pipeline
        .capture_and_encode_next(Duration::from_secs(3))
        .expect("Tier 1 首次桌面抓屏+硬编失败")
        .expect("Tier 1 首帧抓屏不应超时");
    assert_eq!(meta1.tier, DesktopCaptureTier::ExtImageCopyCapture);
    assert!(
        meta1.zero_copy,
        "ext-image-copy-capture-v1 应命中 DMA-BUF 零拷贝路径"
    );
    assert!(
        meta1.timestamp_ns.as_ns() > 0,
        "应提取有效 CLOCK_MONOTONIC 时间戳"
    );
    assert_eq!(meta1.source_width, primary_before.native_width);
    assert_eq!(meta1.source_height, primary_before.native_height);
    assert!(pkt1.is_keyframe);
    sink_initial.push(pkt1);

    // 尝试继续抓取第二帧（若静止桌面 300ms 内无像素更新，不阻塞，以首帧已验证解码）
    if let Ok(Some((_, pkt2))) = pipeline.capture_and_encode_next(Duration::from_millis(300)) {
        sink_initial.push(pkt2);
    }

    let decoded_init = sink_initial
        .verify_with_ffmpeg()
        .expect("初始 1280x720 桌面码流 ffmpeg 解码失败");
    eprintln!(
        "[wayland_ext_capture] initial source={}x{} zero_copy={} damage_rects={} -> encoded={} pkts ({} bytes), decoded={} frames {}x{} pix_fmt={}",
        meta1.source_width,
        meta1.source_height,
        meta1.zero_copy,
        meta1.damage_rects.len(),
        sink_initial.packet_count(),
        sink_initial.total_bytes(),
        decoded_init.frames.len(),
        decoded_init.decoded_width,
        decoded_init.decoded_height,
        decoded_init.decoded_pix_fmt
    );
    assert_eq!(decoded_init.decoded_width, init_w);
    assert_eq!(decoded_init.decoded_height, init_h);
    assert_non_blank_desktop_frame(&decoded_init.frames[0], "wayland-ext-1280x720");

    // 4) 触发真实 Ch1 线缆 SetDisplayResolutionRequest 切到 960x540 -> 验证三帧时序、scale=1.0 与热更新编码
    let resized_w = 960u32;
    let resized_h = 540u32;
    let gate = Arc::new(MediaSessionGate::new());
    let grant = gate.grant();
    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-m2a-wl-resize-{}", std::process::id())).unwrap(),
    );
    let mut auth_session = AuthorizedSession::new(
        "M2A-Test-HMD".to_owned(),
        "127.0.0.1".to_owned(),
        grant,
        shm_writer,
    )
    .with_physical_displays(before_displays.clone());
    let req = SetDisplayResolutionRequest {
        request_id: "m2a-phys-resize-01".to_owned(),
        display_id: primary_before.display_id.clone(),
        resolution: Some(DisplayResolution {
            width: resized_w as f32,
            height: resized_h as f32,
            scale: 2.0, // 客户端即使传非 1.0，服务端线缆规范仍须规范化为 1.0
        }),
    };
    let (wire_events, resize_opt) = auth_session.handle_set_display_resolution(&req);
    assert_eq!(
        wire_events.len(),
        2,
        "物理屏切分辨率必须发出 SetDisplayResolutionResponse + UpdateDisplayLayoutEvent"
    );

    // 经过真实 Ch1 线缆编解码验证契约零偏差
    let encoded_resp = encode_ch1_event(&wire_events[0]);
    let decoded_resp = decode_ch1_event(&encoded_resp).unwrap();
    match decoded_resp {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r)) => {
            assert_eq!(r.request_id, "m2a-phys-resize-01");
            assert_eq!(r.result.unwrap().result_code, 0);
            let res = r.resolution.unwrap();
            assert_eq!(res.width as u32, resized_w);
            assert_eq!(res.height as u32, resized_h);
            assert!((res.scale - 1.0).abs() < f64::EPSILON);
        }
        other => panic!("首帧期望 SetDisplayResolutionResponse，实际={other:?}"),
    }

    let encoded_layout = encode_ch1_event(&wire_events[1]);
    let decoded_layout = decode_ch1_event(&encoded_layout).unwrap();
    match decoded_layout {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(ev)) => {
            assert_eq!(ev.display_info.len(), 1);
            let cur = ev.display_info[0].current_resolution.as_ref().unwrap();
            assert_eq!(cur.width as u32, resized_w);
            assert_eq!(cur.height as u32, resized_h);
            assert!((cur.scale - 1.0).abs() < f64::EPSILON);
        }
        other => panic!("次帧期望 UpdateDisplayLayoutEvent，实际={other:?}"),
    }

    let resize = resize_opt.expect("物理屏切分辨率必须产出 PhysicalStreamResize 管线事件");
    assert_eq!(resize.display_id, primary_before.display_id);
    assert_eq!((resize.width, resize.height), (resized_w, resized_h));

    // 热更新管线目标分辨率（绝不修改宿主合成器物理输出！）并重新抓帧编码
    // 为了在静止桌面下稳定拿到新会话首帧，重新打开 Tier 1 采集源绑定到新分辨率的预处理与编码器
    pipeline
        .reconfigure_stream_resolution(resize.width, resize.height)
        .expect("无损串流切分辨率热更新失败");
    assert_eq!(pipeline.stream_resolution(), (resized_w, resized_h));

    let fresh_cap = DesktopCaptureSource::open_tier(
        ctx.clone(),
        DesktopCaptureTier::ExtImageCopyCapture,
        &cap_cfg,
    )
    .expect("切分辨率后重新拉取首帧失败");
    let mut fresh_cap = fresh_cap;
    let frame_after = fresh_cap
        .capture_next_frame(Duration::from_secs(3))
        .expect("切分辨率后抓屏失败")
        .expect("切分辨率后首帧不应超时");
    assert!(frame_after.is_zero_copy());
    let pkt_resized = pipeline
        .encode_captured_frame(frame_after)
        .expect("切分辨率后硬编失败");
    assert!(pkt_resized.is_keyframe);
    let mut sink_resized = LocalBitstreamVerifierSink::new();
    sink_resized.push(pkt_resized);
    let decoded_resized = sink_resized
        .verify_with_ffmpeg()
        .expect("热更新 960x540 后 ffmpeg 解码失败");
    assert_eq!(decoded_resized.decoded_width, resized_w);
    assert_eq!(decoded_resized.decoded_height, resized_h);
    assert_non_blank_desktop_frame(&decoded_resized.frames[0], "wayland-ext-960x540");

    // 5) 顺带验证第二优先级 `zwlr-screencopy-v1` 在本机也能正常工作
    if available_tiers.contains(&DesktopCaptureTier::WlrScreencopy) {
        let mut wlr_cap = DesktopCaptureSource::open_tier(
            ctx.clone(),
            DesktopCaptureTier::WlrScreencopy,
            &cap_cfg,
        )
        .expect("Tier 2 zwlr-screencopy-v1 打开失败");
        let wlr_frame = wlr_cap
            .capture_next_frame(Duration::from_secs(3))
            .expect("Tier 2 抓帧失败")
            .expect("Tier 2 抓帧不应超时");
        eprintln!(
            "[wayland_wlr_screencopy] captured {}x{} zero_copy={} ts={}",
            wlr_frame.width,
            wlr_frame.height,
            wlr_frame.is_zero_copy(),
            wlr_frame.timestamp_ns.as_ns()
        );
        assert_eq!(wlr_frame.width, primary_before.native_width);
        assert_eq!(wlr_frame.height, primary_before.native_height);
    }

    // 6) 最终严格核验宿主真实物理显示器模式全程未被篡改！
    let after_displays = probe_physical_displays();
    assert_eq!(after_displays.len(), before_displays.len());
    assert_eq!(after_displays[0].native_width, primary_before.native_width);
    assert_eq!(
        after_displays[0].native_height,
        primary_before.native_height
    );
    assert_eq!(after_displays[0].refresh_hz, primary_before.refresh_hz);
    eprintln!(
        "[host_display_integrity] verified physical output unchanged: {}x{}@{}Hz",
        after_displays[0].native_width,
        after_displays[0].native_height,
        after_displays[0].refresh_hz
    );
}

// =============================================================================
// 测试 6：无 GPU / 无 Wayland 隔离降级与单元测试
// =============================================================================

#[test]
fn isolated_headless_physical_display_virtual_dedup_and_restore_token_tests() {
    // 1) 纯无头环境（无 Wayland、无 DRM 目录）物理显示器安全确定性兜底
    let empty_dir = tempfile::tempdir().unwrap();
    let headless = probe_physical_displays_from(None, empty_dir.path());
    assert_eq!(headless.len(), 1);
    assert_eq!(headless[0], PhysicalDisplayInfo::headless_fallback());
    let wire_h = headless[0].to_wire_display_info();
    assert!((wire_h.current_resolution.as_ref().unwrap().scale - 1.0).abs() < f64::EPSILON);

    // 2) 模拟 DRM sysfs 目录去重降序解析（仅 DRM，无 Wayland）
    let drm_dir = empty_dir.path().join("drm");
    let dp1 = drm_dir.join("card0-DP-1");
    fs::create_dir_all(&dp1).unwrap();
    fs::write(dp1.join("status"), "connected\n").unwrap();
    fs::write(
        dp1.join("modes"),
        "1920x1080\n3840x2160\n2560x1440\n3840x2160\n1920x1080i\n",
    )
    .unwrap();
    let hdmi_disc = drm_dir.join("card0-HDMI-A-1");
    fs::create_dir_all(&hdmi_disc).unwrap();
    fs::write(hdmi_disc.join("status"), "disconnected\n").unwrap();
    fs::write(hdmi_disc.join("modes"), "1280x720\n").unwrap();

    let probed = probe_physical_displays_from(None, &drm_dir);
    assert_eq!(probed.len(), 1);
    assert_eq!(probed[0].connector_name, "DP-1");
    // DRM sysfs modes 首行代表当前优选默认模式（1920x1080），线缆列表按像素面积去重降序排列
    assert_eq!(
        (probed[0].native_width, probed[0].native_height),
        (1920, 1080)
    );
    let wire_drm = probed[0].to_wire_display_info();
    let wh_list: Vec<(u32, u32)> = wire_drm
        .resolution_list
        .iter()
        .map(|r| (r.width as u32, r.height as u32))
        .collect();
    assert_eq!(wh_list, vec![(3840, 2160), (2560, 1440), (1920, 1080)]);

    // 3) VirtualDisplayRecord::to_wire_display_info 去重检查（不再含重复 2560x1440）
    let vrec = VirtualDisplayRecord {
        desc: VirtualDisplayDesc {
            display_id: "pico_virt_0".to_owned(),
            width: 2560,
            height: 1440,
            frame_rate: 90,
            position_x: 0,
            position_y: 0,
            rotation: 0,
        },
        display_name: "PICODisplay0".to_owned(),
    };
    let vwire = vrec.to_wire_display_info();
    let v_wh: Vec<(u32, u32)> = vwire
        .resolution_list
        .iter()
        .map(|r| (r.width as u32, r.height as u32))
        .collect();
    let mut unique = v_wh.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        v_wh.len(),
        unique.len(),
        "VirtualDisplayRecord::to_wire_display_info 不应包含重复模式: {v_wh:?}"
    );
    assert!(v_wh.contains(&(2560, 1440)));

    // 4) RestoreTokenStore 在临时隔离目录下持久化读写与清除（绝不写 ~/.config）
    let tok_path = empty_dir.path().join("nested").join("screencast_token");
    let store = RestoreTokenStore::new(&tok_path);
    assert_eq!(store.load(), None);
    store.save("token-alpha-001").unwrap();
    assert_eq!(store.load().as_deref(), Some("token-alpha-001"));
    store.save("token-beta-002").unwrap();
    assert_eq!(store.load().as_deref(), Some("token-beta-002"));
    store.clear().unwrap();
    assert_eq!(store.load(), None);

    // 5) DRM FourCC -> Vulkan 格式映射校验
    assert_eq!(
        map_drm_fourcc_to_vk_format(DRM_FORMAT_XRGB8888),
        Some((vk::Format::B8G8R8A8_UNORM, false))
    );
    assert_eq!(
        map_drm_fourcc_to_vk_format(DRM_FORMAT_ARGB8888),
        Some((vk::Format::B8G8R8A8_UNORM, false))
    );
    assert_eq!(
        map_drm_fourcc_to_vk_format(DRM_FORMAT_XBGR8888),
        Some((vk::Format::R8G8B8A8_UNORM, false))
    );
}

// =============================================================================
// 测试 7（P0-1 回归）：默认生产配置 `AgentRuntimeConfig::production` 后台异步排空，
//                      连续 >= 8 帧含真实内核 `sync_fd`(eventfd) 不死锁、不提前释放、零 FD 泄漏
// =============================================================================

fn create_nonblock_eventfd() -> OwnedFd {
    let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(raw >= 0, "创建测试 eventfd 失败");
    unsafe { OwnedFd::from_raw_fd(raw) }
}

fn signal_eventfd(fd: &OwnedFd) {
    let val: u64 = 1;
    let n = unsafe { libc::write(fd.as_raw_fd(), (&raw const val).cast::<c_void>(), 8) };
    assert_eq!(n, 8, "写入测试 eventfd 失败");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_default_openxr_drainer_handles_10plus_frames_with_sync_fd_zero_leak() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("run"));
    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    // 严格保留 `AgentRuntimeConfig::production` 默认的：
    // - `frame_consume_mode == FrameConsumeMode::DeferredAutoDrain`
    // - `swapchain_alloc_mode == SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 }`
    // - `openxr_frame_tx == None`
    assert_eq!(cfg.frame_consume_mode, FrameConsumeMode::DeferredAutoDrain);
    assert!(cfg.openxr_frame_tx.is_none());

    // 仅做宿主机安全隔离（绝不触碰 ~/.config、宿主机 SHM、托盘或网络广播）
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        env: Vec::new(),
    };
    cfg.shm_name = format!("pico-m2a-p01-{}", std::process::id());
    cfg.audio_backend = Some(Box::new(NullAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
    cfg.tray_backend = Some(Box::new(NullTrayBackend));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo::headless_fallback()]);

    let baseline_eventfds = count_fds_matching("eventfd");
    let handle = start_agent_runtime(cfg)
        .await
        .expect("启动生产默认配置 runtime 失败");
    let sock_path = handle.runtime_paths.openxr_socket();
    let ctrl_tx = handle.control_tx.clone();

    let client_res = tokio::task::spawn_blocking(move || {
        let mut client = RenderIpcClient::new(
            UnixStream::connect(&sock_path).expect("连接隔离 openxr.sock 失败"),
        );
        let (sess_ok, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0u8; 16],
                },
                &[],
            )
            .expect("CreateSession 失败");
        let sid = sess_ok.session_id;

        let (sc_ok, sc_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sid,
                    width: 512,
                    height: 512,
                    format: vk::Format::R8G8B8A8_SRGB.as_raw() as u32,
                    array_size: 1,
                    sample_count: 1,
                    usage_flags: 0x10,
                },
                &[],
            )
            .expect("CreateSwapchain 失败");
        assert_eq!(
            sc_ok.backing.slot_count(),
            3,
            "生产默认配置应为 3 槽 Swapchain"
        );
        drop(sc_fds);
        let sc_id = sc_ok.swapchain_id;

        let submit_one_frame = |client: &mut RenderIpcClient, sync_fd: &OwnedFd| -> u32 {
            let (acq, _) = client
                .call(
                    &AcquireSwapchainImageRequest {
                        session_id: sid,
                        swapchain_id: sc_id,
                    },
                    &[],
                )
                .expect("AcquireSwapchainImage 失败");
            let slot_idx = acq.slot_index;
            let (wait_ok, _) = client
                .call(
                    &WaitSwapchainImageRequest {
                        session_id: sid,
                        swapchain_id: sc_id,
                        timeout_ns: 3_000_000_000,
                    },
                    &[],
                )
                .expect("WaitSwapchainImage 失败");
            assert!(
                !wait_ok.timed_out,
                "WaitSwapchainImage 应在超时内等到槽位归还"
            );
            client
                .call(
                    &ReleaseSwapchainImageRequest {
                        session_id: sid,
                        swapchain_id: sc_id,
                    },
                    &[],
                )
                .expect("ReleaseSwapchainImage 失败");
            let (wf, _) = client
                .call(&WaitFrameRequest { session_id: sid }, &[])
                .expect("WaitFrame 失败");
            client
                .call(&BeginFrameRequest { session_id: sid }, &[])
                .expect("BeginFrame 失败");
            let (ef, _) = client
                .call(
                    &EndFrameRequest {
                        session_id: sid,
                        display_time: wf.predicted_display_time,
                        layers: vec![ProjectionLayerDesc {
                            views: vec![ProjectionViewDesc {
                                sub_image: SwapchainSubImageRect {
                                    swapchain_id: sc_id,
                                    array_index: 0,
                                    x: 0,
                                    y: 0,
                                    width: 512,
                                    height: 512,
                                },
                                orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                                position_xyz: [0.0, 0.0, 0.0],
                                fov_radians: [-0.8, 0.8, 0.8, -0.8],
                            }],
                            render_head_pose: None,
                        }],
                        sync: FrameSyncDesc {
                            has_acquire_fence_fd: true,
                            timeline_semaphore_value: None,
                        },
                    },
                    &[sync_fd.as_fd()],
                )
                .expect("EndFrame 失败");
            assert_eq!(ef.in_flight_slots, vec![(sc_id, slot_idx)]);
            slot_idx
        };

        // 阶段 A：用 3 个未触发的 eventfd 填满全部 3 槽，验证后台排空器绝不会在 sync_fd 就绪前提前释放槽位为可写
        let held_fences = [
            create_nonblock_eventfd(),
            create_nonblock_eventfd(),
            create_nonblock_eventfd(),
        ];
        for fence in &held_fences {
            submit_one_frame(&mut client, fence);
        }
        std::thread::sleep(Duration::from_millis(40));
        let (reserved_acq, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .expect("3 槽均处于 InFlightConsumer 时 AcquireSwapchainImage 应预约最早在途槽位");
        let (poll_wait, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 0,
                },
                &[],
            )
            .expect("WaitSwapchainImage(timeout=0) RPC 应正常应答");
        assert_eq!(poll_wait.slot_index, reserved_acq.slot_index);
        assert!(
            poll_wait.timed_out,
            "sync_fd 尚未触发就绪前，后台排空器绝不可提前将槽位归还为可写"
        );
        assert!(
            matches!(
                client.call(
                    &ReleaseSwapchainImageRequest {
                        session_id: sid,
                        swapchain_id: sc_id,
                    },
                    &[],
                ),
                Err(RenderClientError::Server(
                    RenderRpcError::InvalidSlotTransition { .. }
                ))
            ),
            "WaitSwapchainImage 超时未就绪时禁止提前 ReleaseSwapchainImage"
        );

        // 依次触发前 3 帧的 sync_fd，模拟 GPU 完成渲染写入，并完成刚才已预约槽位的第 4 帧提交流程
        for fence in &held_fences {
            signal_eventfd(fence);
        }
        drop(held_fences);
        let (waited_after_signal, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 3_000_000_000,
                },
                &[],
            )
            .expect("sync_fd 触发后 WaitSwapchainImage 失败");
        assert!(!waited_after_signal.timed_out);
        client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .expect("ReleaseSwapchainImage 失败");
        let (wf_4, _) = client
            .call(&WaitFrameRequest { session_id: sid }, &[])
            .unwrap();
        client
            .call(&BeginFrameRequest { session_id: sid }, &[])
            .unwrap();
        let fence_4 = create_nonblock_eventfd();
        signal_eventfd(&fence_4);
        client
            .call(
                &EndFrameRequest {
                    session_id: sid,
                    display_time: wf_4.predicted_display_time,
                    layers: vec![ProjectionLayerDesc {
                        views: vec![ProjectionViewDesc {
                            sub_image: SwapchainSubImageRect {
                                swapchain_id: sc_id,
                                array_index: 0,
                                x: 0,
                                y: 0,
                                width: 512,
                                height: 512,
                            },
                            orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                            position_xyz: [0.0, 0.0, 0.0],
                            fov_radians: [-0.8, 0.8, 0.8, -0.8],
                        }],
                        render_head_pose: None,
                    }],
                    sync: FrameSyncDesc {
                        has_acquire_fence_fd: true,
                        timeline_semaphore_value: None,
                    },
                },
                &[fence_4.as_fd()],
            )
            .expect("第 4 帧 EndFrame 失败");

        // 阶段 B：连续提交 10 帧（累计 13 帧 >= 8 帧），每帧带异步触发的内核 eventfd，确认全程零死锁
        let mut signal_threads = Vec::new();
        for _ in 0..10u32 {
            let fence = create_nonblock_eventfd();
            submit_one_frame(&mut client, &fence);
            signal_threads.push(std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(4));
                signal_eventfd(&fence);
            }));
        }
        for th in signal_threads {
            th.join().unwrap();
        }

        // 等最后几帧后台排空完成后干净销毁 Swapchain 与 Session
        std::thread::sleep(Duration::from_millis(50));
        client
            .call(
                &DestroySwapchainRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .expect("DestroySwapchain 失败");
        client
            .call(&DestroySessionRequest { session_id: sid }, &[])
            .expect("DestroySession 失败");
    })
    .await;
    client_res.expect("OpenXR 客户端线程 panic");

    // 确认服务端已无任何滞留的 OpenXR 槽位/FD
    let (tx, rx) = oneshot::channel();
    ctrl_tx
        .send(RuntimeControlCommand::QueryHeldOpenXrFds(tx))
        .await
        .unwrap();
    let held_fds = rx.await.unwrap();
    assert_eq!(held_fds, 0, "销毁会话后服务端持有 OpenXR FD 应清零");

    handle.shutdown().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let after_eventfds = count_fds_matching("eventfd");
    assert!(
        after_eventfds <= baseline_eventfds + 2,
        "关闭后本进程 eventfd 存在泄漏: baseline={baseline_eventfds}, after={after_eventfds}"
    );
    eprintln!(
        "[p0_1_prod_drainer] verified 13 frames with real kernel sync_fd(eventfd), held_fds=0, eventfds {baseline_eventfds}->{after_eventfds}"
    );
}

// =============================================================================
// 测试 8（P0-2 回归）：XDG Desktop Portal 预订阅 Request::Response 捕获得立即信号 + 超时保护
// =============================================================================

struct IsolatedDbusDaemon {
    child: Child,
    address: String,
}

impl IsolatedDbusDaemon {
    fn start(dir: &Path) -> Option<Self> {
        let sock_path = dir.join("isolated-portal-dbus.sock");
        let address = format!("unix:path={}", sock_path.display());
        let conf_path = dir.join("isolated-bus.conf");
        let conf = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
    <allow send_type="method_call"/>
    <allow send_type="signal"/>
    <allow send_type="method_return"/>
    <allow send_type="error"/>
  </policy>
</busconfig>
"#
        );
        fs::write(&conf_path, conf).ok()?;
        let child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", conf_path.display()))
            .arg("--nofork")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let deadline = Instant::now() + Duration::from_secs(2);
        while !sock_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !sock_path.exists() {
            return None;
        }
        Some(Self { child, address })
    }
}

impl Drop for IsolatedDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct MockPortalScreenCast;

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl MockPortalScreenCast {
    /// 场景 A：方法返回前立即向预期 Request 路径发送 `Response` 信号（检验预订阅防漏信号）。
    async fn create_session(
        &self,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("缺少 sender".to_owned()))?;
        let token = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "default_tok".to_owned());
        let req_path = portal_request_path_for_sender(sender.as_str(), &token);
        let obj_path = zbus::zvariant::OwnedObjectPath::try_from(req_path.clone())
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        // 刻意在方法返回之前立刻发射 Response 信号，模拟 xdg-desktop-portal 无弹窗即刻响应的竞态
        let mut results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
        results.insert(
            "session_handle".to_owned(),
            zbus::zvariant::Value::from("/org/freedesktop/portal/desktop/session/mock/s1"),
        );
        conn.emit_signal(
            Some(sender.as_str()),
            req_path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        Ok(obj_path)
    }

    /// 场景 B：返回与预期不同的实际路径（兼容旧版 Portal），并在稍后发射信号。
    async fn select_sources(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("缺少 sender".to_owned()))?
            .to_owned();
        let alt_path = "/org/freedesktop/portal/desktop/request/legacy/alt_tok_99".to_owned();
        let obj_path = zbus::zvariant::OwnedObjectPath::try_from(alt_path.clone())
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let conn_cloned = conn.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let mut results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            results.insert("ok".to_owned(), zbus::zvariant::Value::from(true));
            let _ = conn_cloned
                .emit_signal(
                    Some(sender.as_str()),
                    alt_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, results),
                )
                .await;
        });
        Ok(obj_path)
    }

    /// 场景 C：返回 Request 路径后永不发送 Response 信号（检验严格超时绝不无限挂死）。
    async fn start(
        &self,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("缺少 sender".to_owned()))?;
        let token = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "hang_tok".to_owned());
        let req_path = portal_request_path_for_sender(sender.as_str(), &token);
        zbus::zvariant::OwnedObjectPath::try_from(req_path)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_presubscribe_catches_immediate_response_and_enforces_timeout() {
    // 1) 验证预订阅对象路径生成规则
    assert_eq!(
        portal_request_path_for_sender(":1.42", "tok_1"),
        "/org/freedesktop/portal/desktop/request/1_42/tok_1"
    );
    assert_eq!(
        portal_request_path_for_sender("1.99.2", "abc"),
        "/org/freedesktop/portal/desktop/request/1_99_2/abc"
    );

    let tmp = tempfile::tempdir().unwrap();
    let Some(daemon) = IsolatedDbusDaemon::start(tmp.path()) else {
        eprintln!("[skip] 缺少 dbus-daemon，跳过隔离 D-Bus 预订阅竞态实测");
        return;
    };

    let server_conn = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at("/org/freedesktop/portal/desktop", MockPortalScreenCast)
        .unwrap()
        .build()
        .await
        .expect("连接私有 dbus-daemon 服务端失败");

    let client_conn = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .expect("连接私有 dbus-daemon 客户端失败");

    let sc = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )
    .await
    .unwrap();
    let unique = client_conn.unique_name().unwrap().as_str().to_owned();

    // 场景 A：服务端在方法返回前立即发射 Response 信号，预订阅必须无漏信号捕获
    let expected_a = portal_request_path_for_sender(&unique, "tok_immediate");
    let res_a = call_portal_request_with_presubscribe(
        &client_conn,
        Some("org.freedesktop.portal.Desktop"),
        &expected_a,
        Duration::from_secs(2),
        || async {
            let mut opts: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
            opts.insert("handle_token", zbus::zvariant::Value::from("tok_immediate"));
            sc.call("CreateSession", &(opts,))
                .await
                .map_err(|e| DesktopCaptureError::Portal(e.to_string()))
        },
    )
    .await
    .expect("预订阅应捕获方法返回前立即发射的 Response 信号");
    let sess = res_a
        .get("session_handle")
        .and_then(|v| v.downcast_ref::<String>().ok())
        .unwrap();
    assert_eq!(sess, "/org/freedesktop/portal/desktop/session/mock/s1");

    // 场景 B：服务端返回与预期不一致的实际 Request 路径，补订后成功收到 Response
    let expected_b = portal_request_path_for_sender(&unique, "tok_mismatch");
    let res_b = call_portal_request_with_presubscribe(
        &client_conn,
        Some("org.freedesktop.portal.Desktop"),
        &expected_b,
        Duration::from_secs(2),
        || async {
            sc.call("SelectSources", &())
                .await
                .map_err(|e| DesktopCaptureError::Portal(e.to_string()))
        },
    )
    .await
    .expect("路径不一致时补充订阅应成功接收 Response 信号");
    assert_eq!(
        res_b.get("ok").and_then(|v| v.downcast_ref::<bool>().ok()),
        Some(true)
    );

    // 场景 C：服务端永不发送 Response 信号，必须在超时阈值内确定性返回 Portal 错误而非挂死
    let expected_c = portal_request_path_for_sender(&unique, "tok_timeout");
    let t0 = Instant::now();
    let res_c = call_portal_request_with_presubscribe(
        &client_conn,
        Some("org.freedesktop.portal.Desktop"),
        &expected_c,
        Duration::from_millis(150),
        || async {
            let mut opts: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
            opts.insert("handle_token", zbus::zvariant::Value::from("tok_timeout"));
            sc.call("Start", &(opts,))
                .await
                .map_err(|e| DesktopCaptureError::Portal(e.to_string()))
        },
    )
    .await;
    let elapsed = t0.elapsed();
    assert!(
        matches!(res_c, Err(DesktopCaptureError::Portal(ref msg)) if msg.contains("timed out")),
        "无 Response 信号时应返回带超时提示的 DesktopCaptureError::Portal，实际={res_c:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(120) && elapsed < Duration::from_secs(2),
        "超时耗时异常: {elapsed:?}"
    );

    drop(client_conn);
    drop(server_conn);
    drop(daemon);
    eprintln!(
        "[p0_2_portal_presubscribe] immediate signal captured, alt-path fallback ok, timeout triggered in {elapsed:?}"
    );
}

// =============================================================================
// 测试 9（P1-3 回归）：长 GOP（>=30）不手插 IDR 连续编码 24 帧（跨越 16 帧边界）
//                      H.264 / HEVC-8 / HEVC-10 全量 ffmpeg 解码与四象限色块验证
// =============================================================================

#[test]
fn real_gpu_vulkan_video_long_gop_24_frames_wraparound_verify() {
    let _gpu_guard = GPU_E2E_LOCK.blocking_lock();
    let Ok(ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU");
        return;
    };
    if ctx.video_encode_queue_family().is_none() {
        eprintln!("[skip] 当前物理设备缺少 Vulkan Video 编码队列族");
        return;
    }
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg，跳过解码校验");
        return;
    }

    let src_w = 512u32;
    let src_h = 288u32;
    let dst_w = 512u32;
    let dst_h = 288u32;
    let frame_count = 24u32;

    for (profile, label) in [
        (VideoCodecProfile::H264, "LongGOP24-H.264"),
        (VideoCodecProfile::Hevc8Bit, "LongGOP24-HEVC-8bit"),
        (VideoCodecProfile::Hevc10Bit, "LongGOP24-HEVC-10bit"),
    ] {
        let mut cfg = VideoEncoderConfig::new(profile, dst_w, dst_h, 60, 6_000_000);
        cfg.gop_size = 36;

        let mut encoder = VulkanVideoBackend::new(ctx.clone(), cfg)
            .unwrap_or_else(|e| panic!("[{label}] 创建编码器失败: {e}"));
        let mut preprocess =
            FramePreprocessPass::new(ctx.clone(), dst_w, dst_h, profile.required_input_format())
                .unwrap_or_else(|e| panic!("[{label}] 创建预处理失败: {e}"));
        let mut sink = LocalBitstreamVerifierSink::new();

        for frame_idx in 0..frame_count {
            let rgba = build_four_quadrant_rgba(src_w, src_h, frame_idx);
            let uploaded = preprocess
                .upload_cpu_pixels(&rgba, src_w, src_h, src_w * 4, vk::Format::R8G8B8A8_UNORM)
                .unwrap();
            let copy_target = encoder.prepare_input_target();
            preprocess
                .process_frame(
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
                    None,
                    Some(copy_target),
                    || {},
                )
                .unwrap();
            let pkt = encoder
                .encode_prepared_frame(i64::from(frame_idx) * 16_666_667)
                .unwrap_or_else(|e| panic!("[{label}] 第 {frame_idx} 帧编码失败: {e}"));
            if frame_idx == 0 {
                assert!(pkt.is_keyframe, "[{label}] 第 0 帧必须是 IDR");
            }
            sink.push(pkt);
        }

        assert_eq!(sink.packet_count(), frame_count as usize);
        let decoded = sink
            .verify_with_ffmpeg()
            .unwrap_or_else(|e| panic!("[{label}] 24 帧长 GOP 码流 ffmpeg 解码失败: {e}"));
        assert_eq!(decoded.frames.len(), frame_count as usize);
        assert_eq!(
            (decoded.decoded_width, decoded.decoded_height),
            (dst_w, dst_h)
        );
        if profile.is_10bit() {
            assert!(decoded.decoded_pix_fmt.contains("10"));
        } else {
            assert!(!decoded.decoded_pix_fmt.contains("10"));
        }
        for check_idx in [0usize, 15, 16, 23] {
            assert_quadrant_colors(&decoded.frames[check_idx], &format!("{label}-f{check_idx}"));
        }
        eprintln!(
            "[{label}] encoded {frame_count} frames (gop={}, keyframes={}), ffmpeg decoded {} frames {}x{} pix_fmt={}",
            cfg.gop_size,
            sink.keyframe_count(),
            decoded.frames.len(),
            decoded.decoded_width,
            decoded.decoded_height,
            decoded.decoded_pix_fmt
        );
    }
}

// =============================================================================
// 测试 10（P1-4 回归）：PipeWire DMA-BUF modifier EnumFormat Pod、解析与 Buffers dataType 选择
// =============================================================================

#[test]
fn pipewire_enum_format_modifier_pods_and_buffer_datatype_selection() {
    use pipewire::spa::buffer::DataType;
    use pipewire::spa::param::ParamType;
    use pipewire::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use pipewire::spa::param::video::VideoFormat;
    use pipewire::spa::pod::deserialize::PodDeserializer;
    use pipewire::spa::pod::serialize::PodSerializer;
    use pipewire::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
    use pipewire::spa::sys::{
        SPA_PARAM_BUFFERS_dataType, SPA_POD_PROP_FLAG_DONT_FIXATE, SPA_POD_PROP_FLAG_MANDATORY,
    };
    use pipewire::spa::utils::{Choice, ChoiceEnum, Fraction, Id, Rectangle, SpaTypes};

    let mod_tiled: u64 = 0x0300_0000_0060_6014;
    let mod_linear: u64 = 0;

    // 1) 校验生成的 DMA-BUF + SHM 双 SPA_PARAM_EnumFormat Pod 二进制结构
    let offers = vec![PipeWireFormatOffer {
        format: VideoFormat::BGRx,
        modifiers: vec![mod_tiled, mod_linear],
    }];
    let pods = build_pipewire_enum_format_pods(&offers).expect("构建 EnumFormat Pods 失败");
    assert_eq!(pods.len(), 2, "应先输出 DMA-BUF Pod，再追加 SHM 兜底 Pod");

    // Pod 0：DMA-BUF Pod 必须包含 MANDATORY | DONT_FIXATE 的 VideoModifier SPA_CHOICE_Enum
    let (_, val0) = PodDeserializer::deserialize_any_from(&pods[0]).expect("反序列化 Pod 0 失败");
    let Value::Object(obj0) = val0 else {
        panic!("Pod 0 应为 SPA Object");
    };
    assert_eq!(obj0.type_, SpaTypes::ObjectParamFormat.as_raw());
    assert_eq!(obj0.id, ParamType::EnumFormat.as_raw());
    let mod_prop0 = obj0
        .properties
        .iter()
        .find(|p| p.key == FormatProperties::VideoModifier.as_raw())
        .expect("Pod 0 必须携带 SPA_FORMAT_VIDEO_modifier 属性");
    assert_eq!(
        mod_prop0.flags.bits() & (SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE),
        SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE,
        "VideoModifier 必须同时带 MANDATORY 与 DONT_FIXATE 标志"
    );
    match &mod_prop0.value {
        Value::Choice(ChoiceValue::Long(Choice(
            _,
            ChoiceEnum::Enum {
                default,
                alternatives,
            },
        ))) => {
            assert_eq!(*default as u64, mod_tiled);
            let parsed_mods: Vec<u64> = alternatives.iter().map(|&v| v as u64).collect();
            assert_eq!(parsed_mods, vec![mod_tiled, mod_linear]);
        }
        other => panic!("VideoModifier 应为 SPA_CHOICE_Enum 64-bit Long，实际={other:?}"),
    }

    // Pod 1：SHM 兜底 Pod 不得包含 VideoModifier
    let (_, val1) = PodDeserializer::deserialize_any_from(&pods[1]).expect("反序列化 Pod 1 失败");
    let Value::Object(obj1) = val1 else {
        panic!("Pod 1 应为 SPA Object");
    };
    assert!(
        obj1.properties
            .iter()
            .all(|p| p.key != FormatProperties::VideoModifier.as_raw()),
        "SHM 兜底 Pod 不应携带 VideoModifier"
    );

    // 2) 校验 `parse_pipewire_negotiated_format_pod` 对含固定 modifier / 待 fixation / 无 modifier 的解析
    let build_negotiated_pod =
        |fmt: VideoFormat, w: u32, h: u32, modifier_prop: Option<Property>| {
            let mut props = vec![
                Property {
                    key: FormatProperties::MediaType.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(MediaType::Video.as_raw())),
                },
                Property {
                    key: FormatProperties::MediaSubtype.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(MediaSubtype::Raw.as_raw())),
                },
                Property {
                    key: FormatProperties::VideoFormat.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(fmt.as_raw())),
                },
                Property {
                    key: FormatProperties::VideoSize.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Rectangle(Rectangle {
                        width: w,
                        height: h,
                    }),
                },
                Property {
                    key: FormatProperties::VideoFramerate.as_raw(),
                    flags: PropertyFlags::empty(),
                    value: Value::Fraction(Fraction { num: 60, denom: 1 }),
                },
            ];
            if let Some(m) = modifier_prop {
                props.push(m);
            }
            let obj = Object {
                type_: SpaTypes::ObjectParamFormat.as_raw(),
                id: ParamType::Format.as_raw(),
                properties: props,
            };
            PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
                .unwrap()
                .0
                .into_inner()
        };

    let dmabuf_fixed_bytes = build_negotiated_pod(
        VideoFormat::BGRx,
        1920,
        1080,
        Some(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(mod_tiled as i64),
        }),
    );
    let parsed_fixed =
        parse_pipewire_negotiated_format_pod(Pod::from_bytes(&dmabuf_fixed_bytes).unwrap())
            .expect("含固定 VideoModifier 的 Format Pod 解析失败");
    assert_eq!((parsed_fixed.width, parsed_fixed.height), (1920, 1080));
    assert_eq!(parsed_fixed.vk_format, vk::Format::B8G8R8A8_UNORM);
    assert_eq!(parsed_fixed.negotiated_modifier, Some(mod_tiled));
    assert!(!parsed_fixed.needs_modifier_fixation);

    let dmabuf_unfixated_bytes = build_negotiated_pod(
        VideoFormat::BGRx,
        1920,
        1080,
        Some(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::from_bits_retain(
                SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE,
            ),
            value: Value::Choice(ChoiceValue::Long(Choice(
                pipewire::spa::utils::ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: mod_tiled as i64,
                    alternatives: vec![mod_tiled as i64, mod_linear as i64],
                },
            ))),
        }),
    );
    let parsed_unfixated =
        parse_pipewire_negotiated_format_pod(Pod::from_bytes(&dmabuf_unfixated_bytes).unwrap())
            .expect("带 DONT_FIXATE modifier 集合的 Format Pod 解析失败");
    assert!(parsed_unfixated.needs_modifier_fixation);
    assert_eq!(parsed_unfixated.negotiated_modifier, Some(mod_tiled));

    let shm_only_bytes = build_negotiated_pod(VideoFormat::RGBA, 1280, 720, None);
    let parsed_shm =
        parse_pipewire_negotiated_format_pod(Pod::from_bytes(&shm_only_bytes).unwrap())
            .expect("不含 VideoModifier 的 SHM Format Pod 解析失败");
    assert_eq!((parsed_shm.width, parsed_shm.height), (1280, 720));
    assert_eq!(parsed_shm.vk_format, vk::Format::R8G8B8A8_UNORM);
    assert_eq!(parsed_shm.negotiated_modifier, None);
    assert!(!parsed_shm.needs_modifier_fixation);

    // 3) 校验 `build_pipewire_buffers_param_pod(use_dmabuf)` 的 SPA_PARAM_BUFFERS_dataType 掩码
    let extract_datatype_mask = |bytes: &[u8]| -> i32 {
        let (_, val) = PodDeserializer::deserialize_any_from(bytes).unwrap();
        let Value::Object(obj) = val else {
            panic!("Buffers Pod 应为 SPA Object");
        };
        assert_eq!(obj.type_, SpaTypes::ObjectParamBuffers.as_raw());
        assert_eq!(obj.id, ParamType::Buffers.as_raw());
        let prop = obj
            .properties
            .iter()
            .find(|p| p.key == SPA_PARAM_BUFFERS_dataType)
            .expect("缺少 SPA_PARAM_BUFFERS_dataType");
        match &prop.value {
            Value::Choice(ChoiceValue::Int(Choice(_, ChoiceEnum::Flags { default, .. }))) => {
                *default
            }
            other => panic!("dataType 应为 Flags Int Choice，实际={other:?}"),
        }
    };

    let mask_dmabuf = extract_datatype_mask(&build_pipewire_buffers_param_pod(true).unwrap());
    assert_eq!(mask_dmabuf, 1i32 << DataType::DmaBuf.as_raw());

    let mask_shm = extract_datatype_mask(&build_pipewire_buffers_param_pod(false).unwrap());
    assert_eq!(
        mask_shm,
        (1i32 << DataType::MemFd.as_raw()) | (1i32 << DataType::MemPtr.as_raw())
    );
    eprintln!(
        "[p1_4_pipewire_pods] verified DMA-BUF+SHM EnumFormat pods, modifier parser, buffers mask dmabuf=0x{mask_dmabuf:x} shm=0x{mask_shm:x}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hello_xr_vulkan2_runs_smoothly_across_in_flight_consumer_slots() {
    let _serial = GPU_E2E_LOCK.lock().await;
    let hello_xr_bin = Path::new("/usr/bin/hello_xr");
    if !hello_xr_bin.is_file() {
        eprintln!("[skip] 未安装 /usr/bin/hello_xr，跳过真实 hello_xr -g Vulkan2 验证");
        return;
    }
    if VulkanGpuContext::new_default().is_err() {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过真实 hello_xr -g Vulkan2 验证");
        return;
    }

    let cdylib_path = locate_or_build_cdylib();
    let temp = tempfile::tempdir().expect("创建隔离 TempDir 失败");
    let runtime_paths = RuntimePaths::from_dir(temp.path().join("pico-rs"));
    let isolated_cfg_home = temp.path().join("xdg-config");
    fs::create_dir_all(&isolated_cfg_home).unwrap();

    let manifest_path = temp.path().join("openxr_pico_manifest.json");
    let manifest_json = serde_json::json!({
        "file_format_version": "1.0.0",
        "runtime": {
            "name": "pico-rs",
            "library_path": cdylib_path.to_str().expect("cdylib 路径非 UTF-8"),
        }
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest_json).unwrap(),
    )
    .unwrap();

    let (frame_tx, mut frame_rx) = mpsc::channel(16);
    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(temp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        env: Vec::new(),
    };
    cfg.swapchain_alloc_mode = SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 };
    cfg.frame_consume_mode = FrameConsumeMode::Deferred;
    cfg.openxr_frame_tx = Some(frame_tx);
    cfg.audio_backend = Some(Box::new(NullAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
    cfg.tray_backend = Some(Box::new(NullTrayBackend));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo::headless_fallback()]);
    cfg.shm_name = format!("pico-hello-xr-vk2-{}", std::process::id());

    let agent = start_agent_runtime(cfg)
        .await
        .expect("启动隔离 pico-agent 运行时失败");
    let shm_writer = Arc::clone(&agent.shm_writer);
    let control_tx = agent.control_tx.clone();

    // 持续发布 90Hz 有效 HMD 位姿，驱动 hello_xr 进入双目 Swapchain 渲染提交分支
    let pose_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pose_stop_bg = Arc::clone(&pose_stop);
    let pose_task = tokio::spawn(async move {
        let session_gen = 1u64;
        shm_writer.set_session_gen(session_gen);
        shm_writer.update_link_telemetry(0, 2_000, 11_111_111);
        while !pose_stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            let pose = pico_ipc::shm::PoseFrameData {
                sample_time: pico_ipc::time::MonotonicNs::now(),
                hmd: pico_ipc::shm::MotionPoseState {
                    pose: pico_ipc::shm::Posef {
                        orientation: pico_ipc::shm::Quatf {
                            x: 0.0,
                            y: 0.0,
                            z: 0.0,
                            w: 1.0,
                        },
                        position: pico_ipc::shm::Vec3f {
                            x: 0.0,
                            y: 1.6,
                            z: 0.0,
                        },
                    },
                    flags: 0x0F,
                    ..Default::default()
                },
                ..Default::default()
            };
            shm_writer.publish_pose(session_gen, &pose);
            tokio::time::sleep(Duration::from_millis(11)).await;
        }
    });

    // 模拟真实 VR 双目编码管线异步消费耗时（等待每帧 GPU sync_fd + ~8ms 编码耗时后归还槽位）
    let consumed_frames = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let consumed_bg = Arc::clone(&consumed_frames);
    let consumer_task = tokio::spawn(async move {
        while let Some(mut submitted) = frame_rx.recv().await {
            if let Some(sync_fd) = submitted.sync_fd.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let mut pfd = libc::pollfd {
                        fd: sync_fd.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    unsafe { libc::poll(&raw mut pfd, 1, 1000) };
                })
                .await;
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
            for (swapchain_id, slot_index) in submitted.in_flight_slots {
                let (reply_tx, reply_rx) = oneshot::channel();
                if control_tx
                    .send(RuntimeControlCommand::CompleteOpenXrConsume {
                        session_id: submitted.session_id,
                        swapchain_id,
                        slot_index,
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = reply_rx.await;
            }
            consumed_bg.fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    });

    let mut child = Command::new(hello_xr_bin)
        .args(["-g", "Vulkan2"])
        .env("XR_RUNTIME_JSON", &manifest_path)
        .env(ENV_RUNTIME_DIR, runtime_paths.base_dir())
        .env("XDG_CONFIG_HOME", &isolated_cfg_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动隔离 /usr/bin/hello_xr -g Vulkan2 失败");

    let target_frames = 24u32;
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut early_exit = None;
    while consumed_frames.load(std::sync::atomic::Ordering::Acquire) < target_frames {
        if let Some(status) = child.try_wait().expect("检查 hello_xr 状态失败") {
            early_exit = Some(status);
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    if early_exit.is_none()
        && let Some(mut stdin) = child.stdin.take()
    {
        use std::io::Write as _;
        let _ = stdin.write_all(b"\n");
        let _ = stdin.flush();
    }

    let output = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .expect("收集 hello_xr 输出失败");

    pose_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    pose_task.abort();
    consumer_task.abort();
    agent.shutdown().await;

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let stderr_str = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout_str}\n{stderr_str}");
    let total_done = consumed_frames.load(std::sync::atomic::Ordering::Acquire);
    eprintln!(
        "[hello_xr_vulkan2] consumed_frames={total_done} status={}\n{combined}",
        output.status
    );

    assert!(
        !combined.contains("XR_ERROR_CALL_ORDER_INVALID"),
        "hello_xr -g Vulkan2 出现 XR_ERROR_CALL_ORDER_INVALID:\n{combined}"
    );
    assert!(
        early_exit.is_none() && output.status.success(),
        "hello_xr -g Vulkan2 异常退出 (status={}):\n{combined}",
        output.status
    );
    assert!(
        total_done >= target_frames,
        "应至少流畅渲染并归还 {target_frames} 帧（跨越 3 槽多轮复用），实际={total_done}"
    );
}
