use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use ash::vk;
use pico_ipc::control::{
    DesktopPortalCapabilities, DirectDisplayCapabilities, HostCapabilities,
    VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
};
use zbus::zvariant::OwnedValue;

use crate::audio::probe_pipewire_runtime_available;
use crate::gpu_vulkan::probe_vk_video_encode_profile;

use super::compositor_ipc::{probe_compositor_virtual_output_ipc, probe_uinput_writable};
use super::probe_wayland_display_from_env;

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
