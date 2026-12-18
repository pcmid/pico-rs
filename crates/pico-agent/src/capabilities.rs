use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::CStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ash::vk;
use pico_ipc::control::{
    DesktopPortalCapabilities, DirectDisplayCapabilities, HostCapabilities,
    VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
};
use pico_protocol::messages::{DisplayInfo, DisplayResolution, DisplayType};
use wayland_client::protocol::{wl_callback, wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::drm_lease::v1::client::{
    wp_drm_lease_connector_v1, wp_drm_lease_device_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use zbus::zvariant::OwnedValue;

use crate::audio::probe_pipewire_runtime_available;
use crate::gpu_vulkan::probe_vk_video_encode_profile;

/// 运行时动态探测宿主机能力：
/// - 经 `ash` 动态探测 Vulkan 物理设备外部显存/信号量与 Vulkan Video 编码扩展；
/// - 经 `zbus` 进程内 D-Bus 调用标准 XDG Desktop Portal 接口探测 ScreenCast / RemoteDesktop；
/// - 经只读非独占方式探测 `/dev/input/event*` Linux `evdev` 可读键鼠设备（排除自身虚拟设备，绝不调用 `EVIOCGRAB`）；
/// - 经标准 Wayland 线缆协议探测 `ext-image-copy-capture-v1`、`zwlr-screencopy-v1`、`zwp_linux_dmabuf_v1`、剪贴板协议、`wl_output` 与 `wp_drm_lease_device_v1` 可租用连接器数量；
///
/// 绝不按显卡型号或合成器名称硬编码。
pub fn probe_host_capabilities() -> HostCapabilities {
    probe_host_capabilities_and_gpu_name().0
}

/// 同时探测宿主机标准能力矩阵与主 Vulkan 物理显卡真实型号名称（取自 `VkPhysicalDeviceProperties::deviceName`，零硬编码）。
pub fn probe_host_capabilities_and_gpu_name() -> (HostCapabilities, Option<String>) {
    let (video_and_memory, host_gpu_name) = probe_video_and_memory_capabilities_and_gpu();
    let wayland_probe = probe_wayland_display_from_env();
    let mut desktop_portal = probe_xdg_desktop_portal();
    desktop_portal.pipewire_audio = probe_pipewire_runtime_available();
    desktop_portal.wayland_clipboard = wayland_probe.has_clipboard_protocol;
    desktop_portal.wayland_image_copy_capture = wayland_probe.wayland_image_copy_capture;
    desktop_portal.wayland_wlr_screencopy = wayland_probe.wayland_wlr_screencopy;
    desktop_portal.wayland_virtual_pointer = wayland_probe.wayland_virtual_pointer;
    desktop_portal.wayland_virtual_keyboard = wayland_probe.wayland_virtual_keyboard;
    desktop_portal.uinput_writable = probe_uinput_writable();
    desktop_portal.evdev_input_capture =
        crate::host_input_capture::probe_evdev_input_capture_available();
    desktop_portal.compositor_virtual_output_ipc =
        probe_compositor_virtual_output_ipc(wayland_probe.connected);

    (
        HostCapabilities {
            video_and_memory,
            desktop_portal,
            direct_display: DirectDisplayCapabilities {
                wayland_drm_lease_available: wayland_probe.drm_lease_available,
                leasable_connector_count: wayland_probe.leasable_connector_count,
            },
        },
        host_gpu_name,
    )
}

// =============================================================================
// 1. 跨显卡 Vulkan (`ash`) 运行时动态探测
// =============================================================================

#[derive(Debug, Default)]
struct VulkanProbeResult {
    ext_memory_dma_buf: bool,
    ext_memory_opaque_fd: bool,
    ext_semaphore_fd: bool,
    vulkan_video_encode: bool,
    codecs: BTreeSet<VideoCodecCapability>,
    gpu_name: Option<String>,
}

fn probe_video_and_memory_capabilities_and_gpu() -> (VideoAndMemoryCapabilities, Option<String>) {
    let vk = probe_vulkan_extensions_via_ash();
    let (available_encoder_backends, supported_codecs) = if vk.vulkan_video_encode {
        (
            vec![VideoEncoderBackendKind::VulkanVideo],
            vk.codecs.into_iter().collect(),
        )
    } else {
        (Vec::new(), Vec::new())
    };

    (
        VideoAndMemoryCapabilities {
            available_encoder_backends,
            supported_codecs,
            vulkan_external_memory_dma_buf: vk.ext_memory_dma_buf,
            vulkan_external_memory_opaque_fd: vk.ext_memory_opaque_fd,
            vulkan_external_semaphore_fd: vk.ext_semaphore_fd,
        },
        vk.gpu_name,
    )
}

fn probe_vulkan_extensions_via_ash() -> VulkanProbeResult {
    let mut result = VulkanProbeResult::default();
    // SAFETY: 通过 `ash::Entry::load()` 动态加载系统标准 Vulkan Loader 并仅枚举物理设备扩展。
    let Ok(entry) = (unsafe { ash::Entry::load() }) else {
        return result;
    };

    let app_info = vk::ApplicationInfo::default()
        .application_name(c"pico-agent-probe")
        .application_version(1)
        .engine_name(c"pico-rs")
        .engine_version(1)
        .api_version(vk::API_VERSION_1_3);
    let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);

    // SAFETY: `create_info` 有效且创建成功后在离开作用域前必调用 `destroy_instance`。
    let Ok(instance) = (unsafe { entry.create_instance(&create_info, None) }) else {
        return result;
    };

    let vq_inst = ash::khr::video_queue::Instance::new(&entry, &instance);

    if let Ok(phys_devices) = unsafe { instance.enumerate_physical_devices() } {
        let mut best_gpu: Option<(i32, String)> = None;
        for phys in phys_devices {
            let props = unsafe { instance.get_physical_device_properties(phys) };
            let raw_name = props
                .device_name_as_c_str()
                .ok()
                .and_then(|c| c.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let Ok(exts) = (unsafe { instance.enumerate_device_extension_properties(phys) }) else {
                continue;
            };
            let mut has_video_queue = false;
            let mut has_video_enc_queue = false;
            let mut has_h264_ext = false;
            let mut has_h265_ext = false;
            let mut has_dmabuf_ext = false;
            for ext in exts {
                let Ok(cstr) = ext.extension_name_as_c_str() else {
                    continue;
                };
                let Ok(name) = cstr.to_str() else {
                    continue;
                };
                match name {
                    "VK_EXT_external_memory_dma_buf" => {
                        result.ext_memory_dma_buf = true;
                        has_dmabuf_ext = true;
                    }
                    "VK_KHR_external_memory_fd" => result.ext_memory_opaque_fd = true,
                    "VK_KHR_external_semaphore_fd" => result.ext_semaphore_fd = true,
                    "VK_KHR_video_queue" => has_video_queue = true,
                    "VK_KHR_video_encode_queue" => has_video_enc_queue = true,
                    "VK_KHR_video_encode_h264" => has_h264_ext = true,
                    "VK_KHR_video_encode_h265" => has_h265_ext = true,
                    _ => {}
                }
            }
            if let Some(gpu_name) = raw_name {
                let mut score = 0i32;
                if props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU {
                    score += 50;
                } else if props.device_type == vk::PhysicalDeviceType::INTEGRATED_GPU {
                    score += 20;
                }
                if has_video_enc_queue {
                    score += 30;
                }
                if has_dmabuf_ext {
                    score += 10;
                }
                if best_gpu.as_ref().is_none_or(|(best, _)| score > *best) {
                    best_gpu = Some((score, gpu_name));
                }
            }
            if !(has_video_queue && has_video_enc_queue && (has_h264_ext || has_h265_ext)) {
                continue;
            }

            // 通过 VkQueueFamilyVideoPropertiesKHR 精确核查 VIDEO_ENCODE_KHR 队列族操作位
            let qf_len = unsafe { instance.get_physical_device_queue_family_properties2_len(phys) };
            let mut qf_video_props = vec![vk::QueueFamilyVideoPropertiesKHR::default(); qf_len];
            let qf_flags: Vec<vk::QueueFlags> = {
                let mut qf_props: Vec<vk::QueueFamilyProperties2<'_>> = qf_video_props
                    .iter_mut()
                    .map(|vp| vk::QueueFamilyProperties2::default().push_next(vp))
                    .collect();
                unsafe {
                    instance.get_physical_device_queue_family_properties2(phys, &mut qf_props);
                }
                qf_props
                    .iter()
                    .map(|p| p.queue_family_properties.queue_flags)
                    .collect()
            };
            let mut encode_ops = vk::VideoCodecOperationFlagsKHR::empty();
            for (flags, video_props) in qf_flags.iter().zip(qf_video_props.iter()) {
                if flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR) {
                    encode_ops |= video_props.video_codec_operations;
                }
            }

            let mut dev_codecs = Vec::new();
            if has_h264_ext
                && encode_ops.contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H264)
                && probe_vk_video_encode_profile(&vq_inst, phys, VideoCodecCapability::H264)
            {
                dev_codecs.push(VideoCodecCapability::H264);
            }
            if has_h265_ext && encode_ops.contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H265) {
                if probe_vk_video_encode_profile(&vq_inst, phys, VideoCodecCapability::Hevc) {
                    dev_codecs.push(VideoCodecCapability::Hevc);
                }
                if probe_vk_video_encode_profile(&vq_inst, phys, VideoCodecCapability::Hevc10Bit) {
                    dev_codecs.push(VideoCodecCapability::Hevc10Bit);
                }
            }
            if !dev_codecs.is_empty() {
                result.vulkan_video_encode = true;
                result.codecs.extend(dev_codecs);
            }
        }
        result.gpu_name = best_gpu.map(|(_, name)| name);
    }

    // SAFETY: 销毁刚才创建的临时 Vulkan 实例，释放加载器资源。
    unsafe {
        instance.destroy_instance(None);
    }
    result
}

// =============================================================================
// 2. 标准 XDG Desktop Portal 动态探测（进程内 `zbus`，零外部子进程）
// =============================================================================

fn probe_xdg_desktop_portal() -> DesktopPortalCapabilities {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
        && !std::env::var_os("XDG_RUNTIME_DIR")
            .map(|d| PathBuf::from(d).join("bus").exists())
            .unwrap_or(false)
    {
        return DesktopPortalCapabilities::default();
    }

    // 在独立短生命周期 OS 线程中调用 `zbus::blocking`，避免当本函数被调用在 Tokio 运行时线程内时嵌套 `block_on`。
    std::thread::spawn(probe_xdg_desktop_portal_blocking)
        .join()
        .unwrap_or_default()
}

fn probe_xdg_desktop_portal_blocking() -> DesktopPortalCapabilities {
    let mut caps = DesktopPortalCapabilities::default();
    let Ok(builder) = zbus::blocking::connection::Builder::session() else {
        return caps;
    };
    let Ok(conn) = builder.method_timeout(Duration::from_secs(1)).build() else {
        return caps;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.DBus.Properties",
    ) else {
        return caps;
    };

    if let Ok(props) = proxy.call::<_, _, HashMap<String, OwnedValue>>(
        "GetAll",
        &("org.freedesktop.portal.ScreenCast",),
    ) {
        let source_types = extract_zbus_u32(&props, "AvailableSourceTypes").unwrap_or(0);
        let version = extract_zbus_u32(&props, "version").unwrap_or(0);
        let parsed = parse_screencast_portal_values(source_types, version);
        caps.screencast_monitor_source = parsed.monitor;
        caps.screencast_window_source = parsed.window;
        caps.screencast_virtual_source = parsed.virtual_src;
        caps.screencast_multi_stream = parsed.multi_stream;
    }

    if let Ok(props) = proxy.call::<_, _, HashMap<String, OwnedValue>>(
        "GetAll",
        &("org.freedesktop.portal.RemoteDesktop",),
    ) {
        caps.remote_desktop_control =
            extract_zbus_u32(&props, "AvailableDeviceTypes").is_some_and(|mask| mask != 0);
    }

    caps
}

fn extract_zbus_u32(props: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    let val = props.get(key)?;
    if let Ok(v) = u32::try_from(val) {
        return Some(v);
    }
    if let Ok(v) = i32::try_from(val) {
        return u32::try_from(v).ok();
    }
    if let Ok(v) = u64::try_from(val) {
        return u32::try_from(v).ok();
    }
    None
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParsedScreenCastPortal {
    pub monitor: bool,
    pub window: bool,
    pub virtual_src: bool,
    pub multi_stream: bool,
    pub version: u32,
}

pub const fn parse_screencast_portal_values(
    source_types: u32,
    version: u32,
) -> ParsedScreenCastPortal {
    ParsedScreenCastPortal {
        monitor: (source_types & 0x1) != 0,
        window: (source_types & 0x2) != 0,
        virtual_src: (source_types & 0x4) != 0,
        multi_stream: version >= 4 && (source_types & 0x4) != 0,
        version,
    }
}

// =============================================================================
// 3. 标准 Wayland 线缆协议动态探测（抓屏协议、剪贴板、`wl_output` 与 `wp_drm_lease_device_v1`）
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaylandOutputMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_current: bool,
    pub is_preferred: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaylandOutputInfo {
    pub global_name: u32,
    pub name: Option<String>,
    pub description: Option<String>,
    pub make: String,
    pub model: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub transform: i32,
    pub scale: i32,
    pub logical_origin: Option<(i32, i32)>,
    pub logical_size: Option<(u32, u32)>,
    pub modes: Vec<WaylandOutputMode>,
}

impl WaylandOutputInfo {
    fn preferred_active_mode(&self) -> Option<WaylandOutputMode> {
        let valid = |m: &&WaylandOutputMode| m.width > 0 && m.height > 0;
        self.modes
            .iter()
            .rev()
            .find(|m| m.is_current && valid(m))
            .or_else(|| self.modes.iter().rev().find(|m| m.is_preferred && valid(m)))
            .or_else(|| self.modes.iter().rev().find(valid))
            .copied()
    }
    /// Resolve exact Wayland logical geometry `(origin_x, origin_y, logical_width, logical_height)`.
    ///
    /// Prefers `zxdg_output_v1` `logical_position` / `logical_size` (which accurately represent
    /// fractional scaling such as 1.25x/1.5x and output transforms), falling back to swapping
    /// `(native_width, native_height)` on 90°/270° `wl_output::transform` and dividing by
    /// `wl_output::scale.max(1)`.
    pub fn effective_logical_geometry(
        &self,
        native_width: u32,
        native_height: u32,
    ) -> (i32, i32, u32, u32) {
        let (ox, oy) = self
            .logical_origin
            .unwrap_or((self.origin_x, self.origin_y));
        if let Some((lw, lh)) = self.logical_size
            && lw > 0
            && lh > 0
        {
            return (ox, oy, lw, lh);
        }
        let (oriented_w, oriented_h) = if matches!(self.transform, 1 | 3 | 5 | 7) {
            (native_height, native_width)
        } else {
            (native_width, native_height)
        };
        let scale = (self.scale.max(1)) as u32;
        (
            ox,
            oy,
            (oriented_w / scale).max(1),
            (oriented_h / scale).max(1),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaylandProbeResult {
    pub connected: bool,
    pub has_clipboard_protocol: bool,
    pub has_linux_dmabuf: bool,
    pub wayland_image_copy_capture: bool,
    pub wayland_wlr_screencopy: bool,
    pub wayland_virtual_pointer: bool,
    pub wayland_virtual_keyboard: bool,
    pub drm_lease_available: bool,
    pub leasable_connector_count: u32,
    pub outputs: Vec<WaylandOutputInfo>,
}

/// Read-only write-permission probe for `/dev/uinput` (`access(W_OK)`).
/// Never opens `/dev/uinput` or creates a virtual device during capability probing.
pub fn probe_uinput_writable() -> bool {
    probe_uinput_writable_at(c"/dev/uinput")
}

/// Read-only write-permission probe for an injectable path (shared by runtime & tests).
pub fn probe_uinput_writable_at(path: &CStr) -> bool {
    // SAFETY: `path` is a valid NUL-terminated C string; `access()` performs a read-only check.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// Probes unprivileged compositor virtual-output IPCs when running under Wayland.
///
/// Only verifies real compositor IPCs that support standard dynamic virtual outputs:
/// - Hyprland IPC socket (`HYPRLAND_INSTANCE_SIGNATURE`) via read-only `j/monitors` query;
/// - Sway i3-ipc socket (`SWAYSOCK`) via read-only `GET_VERSION` query confirming `sway`;
/// - `NIRI_SOCKET` is explicitly NOT treated as virtual-output capable unless a real virtual
///   output capability exists (niri 26.04 does not support virtual outputs).
///
/// Disconnected physical DRM connectors are never counted as virtual displays.
pub fn probe_compositor_virtual_output_ipc(wayland_connected: bool) -> bool {
    if !wayland_connected {
        return false;
    }

    if let Some(sig) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
        && let Some(sig_str) = sig.to_str()
        && !sig_str.is_empty()
        && !sig_str.contains('/')
        && !sig_str.contains('\\')
        && !sig_str.contains("..")
        && !sig_str.contains('\0')
    {
        let mut candidates = Vec::new();
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
            && !xdg.is_empty()
        {
            candidates.push(
                PathBuf::from(xdg)
                    .join("hypr")
                    .join(sig_str)
                    .join(".socket.sock"),
            );
        }
        candidates.push(
            PathBuf::from("/tmp/hypr")
                .join(sig_str)
                .join(".socket.sock"),
        );
        for candidate in candidates {
            if candidate.exists() && probe_hyprland_virtual_output_ipc_socket(&candidate) {
                return true;
            }
        }
    }

    if let Some(swaysock) = std::env::var_os("SWAYSOCK")
        && !swaysock.is_empty()
    {
        let path = PathBuf::from(swaysock);
        if path.exists() && probe_sway_virtual_output_ipc_socket(&path) {
            return true;
        }
    }

    if let Some(nirisock) = std::env::var_os("NIRI_SOCKET")
        && !nirisock.is_empty()
    {
        let path = PathBuf::from(nirisock);
        if path.exists() && probe_niri_virtual_output_ipc_socket(&path) {
            return true;
        }
    }

    false
}

/// Read-only probe against a Hyprland IPC command socket (`j/monitors`).
pub fn probe_hyprland_virtual_output_ipc_socket(socket_path: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    if stream.write_all(b"j/monitors").is_err() {
        return false;
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut raw = Vec::new();
    let mut limited = stream.take(65_536);
    if limited.read_to_end(&mut raw).is_err() || raw.is_empty() {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(&raw).is_ok_and(|val| val.is_array())
}

/// Read-only probe against a Sway i3-ipc socket (`GET_VERSION`, confirming Sway rather than X11 i3).
pub fn probe_sway_virtual_output_ipc_socket(socket_path: &Path) -> bool {
    const I3_IPC_MAGIC: &[u8; 6] = b"i3-ipc";
    const I3_IPC_MESSAGE_TYPE_GET_VERSION: u32 = 7;

    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));

    let mut req = [0u8; 14];
    req[..6].copy_from_slice(I3_IPC_MAGIC);
    req[6..10].copy_from_slice(&0u32.to_le_bytes());
    req[10..14].copy_from_slice(&I3_IPC_MESSAGE_TYPE_GET_VERSION.to_le_bytes());
    if stream.write_all(&req).is_err() {
        return false;
    }

    let mut hdr = [0u8; 14];
    if stream.read_exact(&mut hdr).is_err() {
        return false;
    }
    if &hdr[..6] != I3_IPC_MAGIC {
        return false;
    }
    let payload_len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
    let msg_type = u32::from_le_bytes([hdr[10], hdr[11], hdr[12], hdr[13]]);
    if msg_type != I3_IPC_MESSAGE_TYPE_GET_VERSION || payload_len == 0 || payload_len > 65_536 {
        return false;
    }
    let mut payload = vec![0u8; payload_len];
    if stream.read_exact(&mut payload).is_err() {
        return false;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&payload) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    let variant_is_sway = obj
        .get("variant")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("sway"));
    let human_mentions_sway = obj
        .get("human_readable")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.to_ascii_lowercase().contains("sway"));
    variant_is_sway || human_mentions_sway
}

/// Read-only probe against a niri IPC socket.
///
/// Current niri (up through 26.04) does not expose dynamic virtual output creation over IPC,
/// so this probe strictly returns `false` without guessing from version strings.
pub fn probe_niri_virtual_output_ipc_socket(_socket_path: &Path) -> bool {
    false
}

pub fn resolve_wayland_socket_from_env() -> Option<PathBuf> {
    let display = std::env::var_os("WAYLAND_DISPLAY")?;
    let display_path = PathBuf::from(&display);
    if display_path.is_absolute() {
        Some(display_path)
    } else {
        let xdg = std::env::var_os("XDG_RUNTIME_DIR")?;
        Some(PathBuf::from(xdg).join(display_path))
    }
}

pub(crate) fn probe_wayland_display_from_env() -> WaylandProbeResult {
    let Some(socket_path) = resolve_wayland_socket_from_env() else {
        return WaylandProbeResult::default();
    };
    probe_wayland_socket(&socket_path)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaylandProbeScope {
    GlobalsOnly,
    OutputsOnly,
    Full,
}

struct TrackedWaylandOutput {
    proxy: wl_output::WlOutput,
    xdg_proxy: Option<zxdg_output_v1::ZxdgOutputV1>,
    bound_version: u32,
    wl_done: bool,
    info: WaylandOutputInfo,
}

struct WaylandProbeState {
    scope: WaylandProbeScope,
    live_hotplug: bool,
    sync_stage_done: u8,
    has_ext_copy_capture_mgr: bool,
    has_ext_output_source_mgr: bool,
    pending_drm_leases: Vec<(u32, u32)>,
    pending_outputs: Vec<(u32, u32)>,
    pending_xdg_mgr: Option<(u32, u32)>,
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    lease_devices: Vec<wp_drm_lease_device_v1::WpDrmLeaseDeviceV1>,
    lease_connectors: Vec<wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1>,
    outputs: BTreeMap<u32, TrackedWaylandOutput>,
    result: WaylandProbeResult,
}

impl WaylandProbeState {
    fn new(scope: WaylandProbeScope) -> Self {
        Self {
            scope,
            live_hotplug: false,
            sync_stage_done: 0,
            has_ext_copy_capture_mgr: false,
            has_ext_output_source_mgr: false,
            pending_drm_leases: Vec::new(),
            pending_outputs: Vec::new(),
            pending_xdg_mgr: None,
            xdg_mgr: None,
            lease_devices: Vec::new(),
            lease_connectors: Vec::new(),
            outputs: BTreeMap::new(),
            result: WaylandProbeResult {
                connected: true,
                ..WaylandProbeResult::default()
            },
        }
    }

    fn bind_output(
        &mut self,
        registry: &wl_registry::WlRegistry,
        qh: &QueueHandle<Self>,
        global_name: u32,
        version: u32,
    ) {
        if self.outputs.contains_key(&global_name) {
            return;
        }
        let ver = version.clamp(1, 4);
        let proxy = registry.bind::<wl_output::WlOutput, _, _>(global_name, ver, qh, global_name);
        let xdg_proxy = self
            .xdg_mgr
            .as_ref()
            .map(|mgr| mgr.get_xdg_output(&proxy, qh, global_name));
        self.outputs.insert(
            global_name,
            TrackedWaylandOutput {
                proxy,
                xdg_proxy,
                bound_version: ver,
                wl_done: ver < 2,
                info: WaylandOutputInfo {
                    global_name,
                    scale: 1,
                    ..WaylandOutputInfo::default()
                },
            },
        );
    }

    fn bind_initial_targets(
        &mut self,
        registry: &wl_registry::WlRegistry,
        qh: &QueueHandle<Self>,
    ) -> bool {
        let mut bound_any = false;
        if self.scope == WaylandProbeScope::Full {
            for (name, ver) in std::mem::take(&mut self.pending_drm_leases) {
                let dev = registry.bind::<wp_drm_lease_device_v1::WpDrmLeaseDeviceV1, _, _>(
                    name,
                    ver,
                    qh,
                    (),
                );
                self.lease_devices.push(dev);
                bound_any = true;
            }
        } else {
            self.pending_drm_leases.clear();
        }

        if matches!(
            self.scope,
            WaylandProbeScope::Full | WaylandProbeScope::OutputsOnly
        ) {
            let pending_outputs = std::mem::take(&mut self.pending_outputs);
            if (!pending_outputs.is_empty() || self.live_hotplug)
                && self.xdg_mgr.is_none()
                && let Some((mgr_name, mgr_ver)) = self.pending_xdg_mgr.take()
            {
                let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                    mgr_name,
                    mgr_ver,
                    qh,
                    (),
                );
                self.xdg_mgr = Some(mgr);
                bound_any = true;
            }
            for (name, ver) in pending_outputs {
                self.bind_output(registry, qh, name, ver);
                bound_any = true;
            }
        } else {
            self.pending_outputs.clear();
        }
        bound_any
    }

    fn finalize_result(&mut self) -> WaylandProbeResult {
        self.result.wayland_image_copy_capture =
            self.has_ext_copy_capture_mgr && self.has_ext_output_source_mgr;
        self.result.outputs = self.outputs.values().map(|o| o.info.clone()).collect();
        self.result.clone()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandProbeState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_data_device_manager"
                | "zwlr_data_control_manager_v1"
                | "ext_data_control_manager_v1" => {
                    state.result.has_clipboard_protocol = true;
                }
                "zwp_linux_dmabuf_v1" => {
                    state.result.has_linux_dmabuf = true;
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.has_ext_copy_capture_mgr = true;
                    state.result.wayland_image_copy_capture =
                        state.has_ext_copy_capture_mgr && state.has_ext_output_source_mgr;
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.has_ext_output_source_mgr = true;
                    state.result.wayland_image_copy_capture =
                        state.has_ext_copy_capture_mgr && state.has_ext_output_source_mgr;
                }
                "zwlr_screencopy_manager_v1" => {
                    state.result.wayland_wlr_screencopy = true;
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.result.wayland_virtual_pointer = true;
                }
                "zwp_virtual_keyboard_manager_v1" => {
                    state.result.wayland_virtual_keyboard = true;
                }
                "wp_drm_lease_device_v1" => {
                    state.result.drm_lease_available = true;
                    if !state.live_hotplug {
                        state.pending_drm_leases.push((name, version.min(1)));
                    }
                }
                "zxdg_output_manager_v1" => {
                    let ver = version.clamp(1, 3);
                    if state.live_hotplug && state.xdg_mgr.is_none() {
                        let mgr = registry
                            .bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                                name,
                                ver,
                                qh,
                                (),
                            );
                        for (&out_global, tracked) in &mut state.outputs {
                            if tracked.xdg_proxy.is_none() {
                                tracked.xdg_proxy =
                                    Some(mgr.get_xdg_output(&tracked.proxy, qh, out_global));
                            }
                        }
                        state.xdg_mgr = Some(mgr);
                    } else if state.pending_xdg_mgr.is_none() {
                        state.pending_xdg_mgr = Some((name, ver));
                    }
                }
                "wl_output" => {
                    if state.live_hotplug {
                        state.bind_output(registry, qh, name, version);
                    } else {
                        state.pending_outputs.push((name, version));
                    }
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(removed) = state.outputs.remove(&name) {
                    if let Some(xdg) = removed.xdg_proxy {
                        xdg.destroy();
                    }
                    if removed.bound_version >= 3 {
                        removed.proxy.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u8> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        &stage: &u8,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) && stage > state.sync_stage_done {
            state.sync_stage_done = stage;
        }
    }
}

impl Dispatch<wp_drm_lease_device_v1::WpDrmLeaseDeviceV1, ()> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &wp_drm_lease_device_v1::WpDrmLeaseDeviceV1,
        event: wp_drm_lease_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_drm_lease_device_v1::Event::DrmFd { fd } => {
                drop(fd);
            }
            wp_drm_lease_device_v1::Event::Connector { id } => {
                state.result.leasable_connector_count =
                    state.result.leasable_connector_count.saturating_add(1);
                state.lease_connectors.push(id);
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        WaylandProbeState,
        wp_drm_lease_device_v1::WpDrmLeaseDeviceV1,
        [
            wp_drm_lease_device_v1::EVT_CONNECTOR_OPCODE => (
                wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1,
                ()
            ),
        ]
    );
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(&global_name) else {
            return;
        };
        let info = &mut entry.info;
        match event {
            wl_output::Event::Geometry {
                x,
                y,
                make,
                model,
                transform,
                ..
            } => {
                info.origin_x = x;
                info.origin_y = y;
                info.make = make;
                info.model = model;
                info.transform = u32::from(transform) as i32;
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                if width > 0 && height > 0 {
                    let refresh_hz = if refresh > 0 {
                        ((refresh as u64).saturating_add(500) / 1000).max(1) as u32
                    } else {
                        60
                    };
                    let (is_current, is_preferred) = match flags {
                        WEnum::Value(f) => (
                            f.contains(wl_output::Mode::Current),
                            f.contains(wl_output::Mode::Preferred),
                        ),
                        WEnum::Unknown(raw) => ((raw & 0x1) != 0, (raw & 0x2) != 0),
                    };
                    info.modes.push(WaylandOutputMode {
                        width: width as u32,
                        height: height as u32,
                        refresh_hz,
                        is_current,
                        is_preferred,
                    });
                }
            }
            wl_output::Event::Scale { factor } => {
                if factor > 0 {
                    info.scale = factor;
                }
            }
            wl_output::Event::Name { name } if !name.is_empty() => {
                info.name = Some(name);
            }
            wl_output::Event::Description { description } if !description.is_empty() => {
                info.description = Some(description);
            }
            wl_output::Event::Done => {
                entry.wl_done = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(&global_name) else {
            return;
        };
        let info = &mut entry.info;
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                info.logical_origin = Some((x, y));
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                if width > 0 && height > 0 {
                    info.logical_size = Some((width as u32, height as u32));
                }
            }
            zxdg_output_v1::Event::Name { name } if !name.is_empty() && info.name.is_none() => {
                info.name = Some(name);
            }
            zxdg_output_v1::Event::Description { description }
                if !description.is_empty() && info.description.is_none() =>
            {
                info.description = Some(description);
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandProbeState: ignore wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1);
delegate_noop!(WaylandProbeState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

fn dispatch_wayland_probe_until<F>(
    conn: &Connection,
    queue: &mut EventQueue<WaylandProbeState>,
    state: &mut WaylandProbeState,
    deadline: Instant,
    is_done: F,
) -> bool
where
    F: Fn(&WaylandProbeState) -> bool,
{
    loop {
        if queue.dispatch_pending(state).is_err() {
            return false;
        }
        if is_done(state) {
            return true;
        }
        if conn.flush().is_err() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd().as_raw_fd();
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&raw mut pfd, 1, remaining_ms.max(1)) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return false;
            }
            if rc == 0 {
                return false;
            }
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(ref err))
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => {
                    let _ = queue.dispatch_pending(state);
                    return is_done(state);
                }
            }
        }
    }
}

fn run_wayland_probe_on_connection(
    conn: &Connection,
    scope: WaylandProbeScope,
    timeout: Duration,
    keep_hotplug: bool,
) -> (
    EventQueue<WaylandProbeState>,
    WaylandProbeState,
    wl_registry::WlRegistry,
) {
    let mut queue = conn.new_event_queue::<WaylandProbeState>();
    let qh = queue.handle();
    let display = conn.display();
    let registry = display.get_registry(&qh, ());
    let _cb1 = display.sync(&qh, 1u8);
    let mut state = WaylandProbeState::new(scope);
    let deadline = Instant::now() + timeout;

    if !dispatch_wayland_probe_until(conn, &mut queue, &mut state, deadline, |s| {
        s.sync_stage_done >= 1
    }) {
        return (queue, state, registry);
    }

    if keep_hotplug {
        state.live_hotplug = true;
    }
    let bound_any = state.bind_initial_targets(&registry, &qh);
    if bound_any {
        let _cb2 = display.sync(&qh, 2u8);
        let _ = dispatch_wayland_probe_until(conn, &mut queue, &mut state, deadline, |s| {
            s.sync_stage_done >= 2
        });
    }
    (queue, state, registry)
}

/// 在已建立的 `wayland_client::Connection` 上只读探测协议支持标志（不 bind 任何对象，可供后续抓屏会话直接复用同一条连接）。
pub(crate) fn probe_wayland_globals_on_connection(conn: &Connection) -> WaylandProbeResult {
    let (_queue, mut state, _registry) = run_wayland_probe_on_connection(
        conn,
        WaylandProbeScope::GlobalsOnly,
        Duration::from_millis(500),
        false,
    );
    state.finalize_result()
}

pub fn probe_wayland_socket(socket_path: &Path) -> WaylandProbeResult {
    probe_wayland_socket_scoped(socket_path, WaylandProbeScope::Full)
}

fn probe_wayland_socket_scoped(socket_path: &Path, scope: WaylandProbeScope) -> WaylandProbeResult {
    let Ok(stream) = UnixStream::connect(socket_path) else {
        return WaylandProbeResult::default();
    };
    let Ok(conn) = Connection::from_socket(stream) else {
        return WaylandProbeResult::default();
    };
    let (_queue, mut state, _registry) =
        run_wayland_probe_on_connection(&conn, scope, Duration::from_millis(500), false);
    state.finalize_result()
}

fn find_ready_output_in_state(
    state: &WaylandProbeState,
    expected_name: &str,
) -> Option<(WaylandOutputInfo, WaylandOutputMode)> {
    let tracked = state
        .outputs
        .values()
        .find(|o| o.wl_done && o.info.name.as_deref() == Some(expected_name))?;
    let mode = tracked.info.preferred_active_mode()?;
    Some((tracked.info.clone(), mode))
}

/// 单连接事件驱动等待目标 Wayland `wl_output` 上线并具备有效显示模式（零循环新建/关闭短连接轮询）。
pub(crate) fn wait_for_wayland_output(
    socket_path: &Path,
    expected_name: &str,
    timeout: Duration,
) -> Result<(WaylandOutputInfo, WaylandOutputMode), String> {
    let deadline = Instant::now() + timeout;
    let stream = UnixStream::connect(socket_path).map_err(|e| {
        format!(
            "failed to connect Wayland socket '{}' while waiting for '{}': {e}",
            socket_path.display(),
            expected_name
        )
    })?;
    let conn = Connection::from_socket(stream).map_err(|e| {
        format!(
            "failed to initialize Wayland connection on '{}' while waiting for '{}': {e}",
            socket_path.display(),
            expected_name
        )
    })?;

    let initial_budget = deadline.saturating_duration_since(Instant::now());
    let (mut queue, mut state, _registry) = run_wayland_probe_on_connection(
        &conn,
        WaylandProbeScope::OutputsOnly,
        initial_budget,
        true,
    );

    if let Some(found) = find_ready_output_in_state(&state, expected_name) {
        return Ok(found);
    }

    if dispatch_wayland_probe_until(&conn, &mut queue, &mut state, deadline, |s| {
        find_ready_output_in_state(s, expected_name).is_some()
    }) && let Some(found) = find_ready_output_in_state(&state, expected_name)
    {
        return Ok(found);
    }

    Err(format!(
        "timed out after {:?} waiting for Wayland wl_output '{}' to become ready",
        timeout, expected_name
    ))
}

// =============================================================================
// 4. 真实物理显示器模式探测（Wayland `wl_output` + `/sys/class/drm/card*-*/modes`）
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalDisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalDisplayInfo {
    pub display_id: String,
    pub connector_name: String,
    pub display_name: String,
    pub native_width: u32,
    pub native_height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub stream_width: u32,
    pub stream_height: u32,
    pub refresh_hz: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub rotation_clockwise_degree: i32,
    pub main_display: bool,
    pub modes: Vec<PhysicalDisplayMode>,
}

/// 物理桌面串流上报与协商帧率上限（对应 4K@60Hz / 81,920 kbps，避免高刷物理屏协商出 4K120 压爆硬编）。
pub const PHYSICAL_DESKTOP_MAX_STREAM_FPS: u32 = 60;
/// 虚拟屏串流协商帧率上限（保持最高 90 Hz）。
pub const VIRTUAL_DESKTOP_MAX_STREAM_FPS: u32 = 90;

/// 按物理屏 / 虚拟屏分类将桌面串流帧率钳制到合法区间（物理屏 30..=60 Hz，虚拟屏 30..=90 Hz）。
pub const fn clamp_desktop_stream_fps(requested_fps: u32, is_virtual: bool) -> u32 {
    let max_fps = if is_virtual {
        VIRTUAL_DESKTOP_MAX_STREAM_FPS
    } else {
        PHYSICAL_DESKTOP_MAX_STREAM_FPS
    };
    let floored = if requested_fps < 30 {
        30
    } else {
        requested_fps
    };
    if floored > max_fps { max_fps } else { floored }
}

/// Physical display ID range: strictly 9-digit non-zero decimal (`100_000_001..=499_999_999`).
/// Losslessly parses as `u64`/`u32` and fits inside the 10-byte NUL-terminated `display_id_nul`
/// wire slot of `UpdateDesktopStreamingStatisticsEvent` (`9 digits + '\0' == 10 bytes`).
const PHYSICAL_DISPLAY_ID_BASE: u64 = 100_000_001;
const PHYSICAL_DISPLAY_ID_SPAN: u64 = 399_999_999;

/// Virtual display ID range: strictly 9-digit non-zero decimal (`500_000_001..=999_999_999`),
/// disjoint from physical display IDs while also fitting the 10-byte NUL-terminated wire slot.
const VIRTUAL_DISPLAY_ID_BASE: u64 = 500_000_001;
const VIRTUAL_DISPLAY_ID_SPAN: u64 = 499_999_999;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Derive a deterministic, unique, non-zero 9-digit decimal wire `display_id` for a physical
/// display connector name (e.g. `"DP-1"` -> `"312458901"`).
pub fn stable_physical_display_id(
    connector_name: &str,
    used_ids: &mut std::collections::BTreeSet<String>,
) -> String {
    let normalized = connector_name.trim();
    let seed = if normalized.is_empty() {
        b"PrimaryDisplay".as_slice()
    } else {
        normalized.as_bytes()
    };
    let mut offset = fnv1a_64(seed) % PHYSICAL_DISPLAY_ID_SPAN;
    loop {
        let candidate = (PHYSICAL_DISPLAY_ID_BASE + offset).to_string();
        if used_ids.insert(candidate.clone()) {
            return candidate;
        }
        offset = (offset + 1) % PHYSICAL_DISPLAY_ID_SPAN;
    }
}

/// Derive a deterministic, unique, non-zero 9-digit decimal wire `display_id` for a dynamic
/// virtual display slot (`session_gen`, `seq`).
pub fn stable_virtual_display_id(
    session_gen: u64,
    seq: u32,
    used_ids: &std::collections::BTreeSet<String>,
) -> String {
    let mut seed = [0u8; 12];
    seed[..8].copy_from_slice(&session_gen.to_le_bytes());
    seed[8..12].copy_from_slice(&seq.to_le_bytes());
    let mut offset = fnv1a_64(&seed) % VIRTUAL_DISPLAY_ID_SPAN;
    loop {
        let candidate = (VIRTUAL_DISPLAY_ID_BASE + offset).to_string();
        if !used_ids.contains(&candidate) {
            return candidate;
        }
        offset = (offset + 1) % VIRTUAL_DISPLAY_ID_SPAN;
    }
}

impl PhysicalDisplayInfo {
    /// 纯无头环境（既无 Wayland 也无已连接 DRM 输出）下的安全确定性兜底物理屏描述。
    pub fn headless_fallback() -> Self {
        let mut used = std::collections::BTreeSet::new();
        let display_id = stable_physical_display_id("PrimaryDisplay", &mut used);
        Self {
            display_id,
            connector_name: "PrimaryDisplay".to_owned(),
            display_name: "PrimaryDisplay".to_owned(),
            native_width: 1920,
            native_height: 1080,
            logical_width: 1920,
            logical_height: 1080,
            stream_width: 1920,
            stream_height: 1080,
            refresh_hz: 60,
            origin_x: 0,
            origin_y: 0,
            rotation_clockwise_degree: 0,
            main_display: true,
            modes: vec![PhysicalDisplayMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            }],
        }
    }

    pub fn effective_logical_width(&self) -> u32 {
        if self.logical_width > 0 {
            self.logical_width
        } else if matches!(self.rotation_clockwise_degree.rem_euclid(360), 90 | 270) {
            self.native_height.max(1)
        } else {
            self.native_width.max(1)
        }
    }

    pub fn effective_logical_height(&self) -> u32 {
        if self.logical_height > 0 {
            self.logical_height
        } else if matches!(self.rotation_clockwise_degree.rem_euclid(360), 90 | 270) {
            self.native_width.max(1)
        } else {
            self.native_height.max(1)
        }
    }

    /// 转换为阶段 1 实证线缆 `DisplayInfo`（`scale` 恒填 `1.0`，模式列表已去重降序排列）。
    pub fn to_wire_display_info(&self) -> DisplayInfo {
        let mut raw_modes = self.modes.clone();
        raw_modes.push(PhysicalDisplayMode {
            width: self.native_width,
            height: self.native_height,
            refresh_hz: self.refresh_hz,
        });
        raw_modes.push(PhysicalDisplayMode {
            width: self.stream_width,
            height: self.stream_height,
            refresh_hz: self.refresh_hz,
        });
        let deduped = dedup_and_sort_display_modes(raw_modes);
        let resolution_list = deduped
            .into_iter()
            .map(|m| DisplayResolution {
                width: m.width as f32,
                height: m.height as f32,
                scale: 1.0,
            })
            .collect();

        DisplayInfo {
            display_id: self.display_id.clone(),
            display_type: DisplayType::Physical.as_i32(),
            display_name: self.display_name.clone(),
            // 物理桌面串流上报上限设为 60 Hz，与 docs/STAGE2_PROTOCOL_SPEC.md 4K@60Hz / 81,920 kbps 一致
            refresh_rate_khz: self.refresh_hz.clamp(1, PHYSICAL_DESKTOP_MAX_STREAM_FPS),
            main_display: self.main_display,
            connected: true,
            capturable: true,
            origin_x: self.origin_x as f32,
            origin_y: self.origin_y as f32,
            current_resolution: Some(DisplayResolution {
                width: self.stream_width as f32,
                height: self.stream_height as f32,
                scale: 1.0,
            }),
            resolution_list,
            rotation_clockwise_degree: self.rotation_clockwise_degree,
        }
    }
}

/// 按分辨率像素面积、宽、高、刷新率降序排列并按 `(width, height)` 去重（同分辨率保留最高刷新率）。
pub fn dedup_and_sort_display_modes(
    modes: impl IntoIterator<Item = PhysicalDisplayMode>,
) -> Vec<PhysicalDisplayMode> {
    let mut best_by_wh: BTreeMap<(u32, u32), u32> = BTreeMap::new();
    for m in modes {
        if m.width == 0 || m.height == 0 {
            continue;
        }
        let hz = m.refresh_hz.max(1);
        best_by_wh
            .entry((m.width, m.height))
            .and_modify(|prev| {
                if hz > *prev {
                    *prev = hz;
                }
            })
            .or_insert(hz);
    }
    let mut list: Vec<PhysicalDisplayMode> = best_by_wh
        .into_iter()
        .map(|((width, height), refresh_hz)| PhysicalDisplayMode {
            width,
            height,
            refresh_hz,
        })
        .collect();
    list.sort_by(|a, b| {
        let area_a = u64::from(a.width).saturating_mul(u64::from(a.height));
        let area_b = u64::from(b.width).saturating_mul(u64::from(b.height));
        area_b
            .cmp(&area_a)
            .then_with(|| b.width.cmp(&a.width))
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
    });
    list
}

/// 解析 `/sys/class/drm/card*-*/modes` 单行模式文本（如 `"3840x2160"`、`"1920x1080i"`）。
pub fn parse_drm_mode_line(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (w_part, rest) = trimmed.split_once('x')?;
    let width = w_part.parse::<u32>().ok()?;
    let h_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let height = h_digits.parse::<u32>().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// 扫描指定 DRM sysfs 目录下的 `card*-*` 已连接显示器模式列表，按连接器名（如 `DP-2`）聚合。
pub fn probe_drm_connector_modes(drm_dir: &Path) -> BTreeMap<String, Vec<(u32, u32)>> {
    let mut out: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(drm_dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = fname.strip_prefix("card") else {
            continue;
        };
        let Some((card_idx, connector_name)) = rest.split_once('-') else {
            continue;
        };
        if card_idx.is_empty()
            || !card_idx.bytes().all(|b| b.is_ascii_digit())
            || connector_name.is_empty()
        {
            continue;
        }
        let status_path = path.join("status");
        let Ok(status_raw) = fs::read_to_string(&status_path) else {
            continue;
        };
        if status_raw.trim() != "connected" {
            continue;
        }
        let modes_path = path.join("modes");
        let Ok(modes_raw) = fs::read_to_string(&modes_path) else {
            continue;
        };
        let modes: Vec<(u32, u32)> = modes_raw.lines().filter_map(parse_drm_mode_line).collect();
        if !modes.is_empty() {
            out.insert(connector_name.to_owned(), modes);
        }
    }

    out
}

const fn wayland_transform_to_clockwise_deg(transform: i32) -> i32 {
    match transform {
        1 | 5 => 90,
        2 | 6 => 180,
        3 | 7 => 270,
        _ => 0,
    }
}

/// 探测本机真实物理显示器（优先组合当前 `$WAYLAND_DISPLAY` 的 `wl_output` 与 `/sys/class/drm/card*-*/modes`；
/// 纯无头环境下返回确定性兜底屏）。
pub fn probe_physical_displays() -> Vec<PhysicalDisplayInfo> {
    let wl_sock = resolve_wayland_socket_from_env();
    probe_physical_displays_from(wl_sock.as_deref(), Path::new("/sys/class/drm"))
}

/// 可注入 Wayland 套接字路径与 DRM sysfs 目录的物理显示器探测入口（生产与隔离单测共用）。
pub fn probe_physical_displays_from(
    wayland_socket: Option<&Path>,
    drm_dir: &Path,
) -> Vec<PhysicalDisplayInfo> {
    let drm_connectors = probe_drm_connector_modes(drm_dir);
    let wl_outputs = wayland_socket
        .map(|sock| probe_wayland_socket_scoped(sock, WaylandProbeScope::OutputsOnly))
        .map(|r| r.outputs)
        .unwrap_or_default();

    let mut displays = Vec::new();
    let mut used_ids = std::collections::BTreeSet::new();
    if !wl_outputs.is_empty() {
        for (idx, out) in wl_outputs.iter().enumerate() {
            let current_mode = out.preferred_active_mode();

            let connector_name = out
                .name
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if wl_outputs.len() == 1 && drm_connectors.len() == 1 {
                        drm_connectors.keys().next().cloned()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| format!("Output{idx}"));

            let drm_modes_for_conn = drm_connectors.get(&connector_name).or_else(|| {
                if wl_outputs.len() == 1 && drm_connectors.len() == 1 {
                    drm_connectors.values().next()
                } else {
                    None
                }
            });

            let (native_width, native_height, refresh_hz) = if let Some(cur) = current_mode {
                (cur.width, cur.height, cur.refresh_hz.max(1))
            } else if let Some(first_drm) = drm_modes_for_conn.and_then(|v| v.first().copied()) {
                (first_drm.0, first_drm.1, 60)
            } else {
                continue;
            };

            let mut all_modes: Vec<PhysicalDisplayMode> = out
                .modes
                .iter()
                .map(|m| PhysicalDisplayMode {
                    width: m.width,
                    height: m.height,
                    refresh_hz: m.refresh_hz.max(1),
                })
                .collect();
            all_modes.push(PhysicalDisplayMode {
                width: native_width,
                height: native_height,
                refresh_hz,
            });
            if let Some(drm_list) = drm_modes_for_conn {
                for &(w, h) in drm_list {
                    all_modes.push(PhysicalDisplayMode {
                        width: w,
                        height: h,
                        refresh_hz: if w == native_width && h == native_height {
                            refresh_hz
                        } else {
                            60
                        },
                    });
                }
            }
            let modes = dedup_and_sort_display_modes(all_modes);
            let display_name = out
                .name
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if !out.model.trim().is_empty() {
                        Some(out.model.trim().to_owned())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| connector_name.clone());

            let display_id = stable_physical_display_id(&connector_name, &mut used_ids);
            let (origin_x, origin_y, logical_width, logical_height) =
                out.effective_logical_geometry(native_width, native_height);
            displays.push(PhysicalDisplayInfo {
                display_id,
                connector_name,
                display_name,
                native_width,
                native_height,
                logical_width,
                logical_height,
                stream_width: native_width,
                stream_height: native_height,
                refresh_hz,
                origin_x,
                origin_y,
                rotation_clockwise_degree: wayland_transform_to_clockwise_deg(out.transform),
                main_display: idx == 0,
                modes,
            });
        }
    } else if !drm_connectors.is_empty() {
        for (idx, (connector_name, raw_modes)) in drm_connectors.into_iter().enumerate() {
            let Some(&(native_width, native_height)) = raw_modes.first() else {
                continue;
            };
            let modes = dedup_and_sort_display_modes(raw_modes.into_iter().map(|(w, h)| {
                PhysicalDisplayMode {
                    width: w,
                    height: h,
                    refresh_hz: 60,
                }
            }));
            let display_id = stable_physical_display_id(&connector_name, &mut used_ids);
            displays.push(PhysicalDisplayInfo {
                display_id,
                connector_name: connector_name.clone(),
                display_name: connector_name,
                native_width,
                native_height,
                logical_width: native_width,
                logical_height: native_height,
                stream_width: native_width,
                stream_height: native_height,
                refresh_hz: 60,
                origin_x: 0,
                origin_y: 0,
                rotation_clockwise_degree: 0,
                main_display: idx == 0,
                modes,
            });
        }
    }

    if displays.is_empty() {
        displays.push(PhysicalDisplayInfo::headless_fallback());
    }
    displays
}

pub fn encode_wl_message(dst: &mut Vec<u8>, obj_id: u32, opcode: u16, payload: &[u8]) {
    let total_size = (8 + payload.len()) as u16;
    let size_and_op = (u32::from(total_size) << 16) | u32::from(opcode);
    dst.extend_from_slice(&obj_id.to_ne_bytes());
    dst.extend_from_slice(&size_and_op.to_ne_bytes());
    dst.extend_from_slice(payload);
}

pub fn encode_wl_string(dst: &mut Vec<u8>, s: &str) {
    let len_with_nul = (s.len() + 1) as u32;
    dst.extend_from_slice(&len_with_nul.to_ne_bytes());
    dst.extend_from_slice(s.as_bytes());
    dst.push(0);
    while !dst.len().is_multiple_of(4) {
        dst.push(0);
    }
}
