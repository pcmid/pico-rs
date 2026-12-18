//! 跨厂商 Vulkan 外部显存上下文、3 槽 OpenXR Swapchain 分配器与外部信号量 `SYNC_FD` 同步支撑。
//!
//! 设计红线：
//! - 严禁按显卡型号或厂商硬编码，全部能力经 Vulkan 扩展与 `vkGetPhysicalDevice*` 动态探测；
//! - OpenXR Swapchain 在 `sample_count == 1 && array_size == 1` 且物理设备/格式支持时优先采用
//!   `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` + `VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT`；
//!   遇 MSAA、多图层或设备不支持 DRM Modifier 时自动回退 `VK_IMAGE_TILING_OPTIMAL` + `OPAQUE_FD_BIT_KHR`；
//! - 不强开 Vulkan 1.2 `timelineSemaphore` feature，帧同步统一使用二值信号量与 `SYNC_FD`。

use std::collections::BTreeSet;
use std::ffi::CStr;
use std::fmt;
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;
use std::sync::{Arc, Mutex};

use ash::vk;
use pico_ipc::control::VideoCodecCapability;
use pico_ipc::render::{ImportedGpuImageDesc, RenderRpcError, SwapchainBacking};

#[derive(Debug, thiserror::Error)]
pub enum GpuVulkanError {
    #[error("failed to load system Vulkan loader (libvulkan.so.1): {0}")]
    Loader(String),

    #[error("no Vulkan physical device matching deviceUUID")]
    DeviceUuidNotFound,

    #[error("Vulkan API call failed ({op}): {result:?}")]
    VkCall {
        op: &'static str,
        result: vk::Result,
    },

    #[error("physical device missing required queue family or extension: {0}")]
    Unsupported(String),

    #[error("system file descriptor operation failed: {0}")]
    Io(#[from] std::io::Error),
}

impl From<GpuVulkanError> for RenderRpcError {
    fn from(err: GpuVulkanError) -> Self {
        Self::Internal {
            detail: err.to_string(),
        }
    }
}

/// 单个 Vulkan 队列族的编解码操作能力摘要。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoQueueFamilyInfo {
    pub family_index: u32,
    pub queue_count: u32,
    pub supports_encode_h264: bool,
    pub supports_encode_h265: bool,
}

/// 已匹配的跨厂商 Vulkan 物理与逻辑设备上下文（共享给 Swapchain 分配器、Compute 预处理与 Vulkan Video 编码器）。
pub struct VulkanGpuContext {
    _entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    device_uuid: [u8; 16],
    device_name: String,
    device: ash::Device,
    graphics_compute_queue_family: u32,
    graphics_compute_queue: vk::Queue,
    graphics_compute_queue_lock: Mutex<()>,
    video_encode_queue_family: Option<VideoQueueFamilyInfo>,
    video_encode_queue: Option<vk::Queue>,
    video_encode_queue_lock: Mutex<()>,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    ext_mem_fd: Option<ash::khr::external_memory_fd::Device>,
    ext_sem_fd: Option<ash::khr::external_semaphore_fd::Device>,
    ext_drm_modifier: Option<ash::ext::image_drm_format_modifier::Device>,
    enabled_extensions: BTreeSet<String>,
    vk_video_encode_h264: bool,
    vk_video_encode_h265_8bit: bool,
    vk_video_encode_h265_10bit: bool,
}

impl fmt::Debug for VulkanGpuContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanGpuContext")
            .field("device_uuid", &self.device_uuid)
            .field(
                "graphics_compute_queue_family",
                &self.graphics_compute_queue_family,
            )
            .field("video_encode_queue_family", &self.video_encode_queue_family)
            .field("supports_dma_buf", &self.supports_dma_buf_modifier())
            .field("supports_opaque_fd", &self.supports_opaque_fd())
            .field("supports_sync_fd", &self.supports_sync_fd_semaphore())
            .finish()
    }
}

// SAFETY: Vulkan 句柄遵循驱动线程安全规范；共享 `VkQueue` 的提交与等待由内部按队列粒度的 `Mutex` 串行化，对象销毁由 `Arc<VulkanGpuContext>` 保证晚于全部子资源。
unsafe impl Send for VulkanGpuContext {}
unsafe impl Sync for VulkanGpuContext {}

impl VulkanGpuContext {
    /// 按客户端上报的 `vulkan_device_uuid` 精确匹配物理 GPU 并创建跨厂商 Vulkan 上下文。
    pub fn for_device_uuid(target_uuid: [u8; 16]) -> Result<Arc<Self>, GpuVulkanError> {
        if target_uuid == [0u8; 16] {
            return Err(GpuVulkanError::DeviceUuidNotFound);
        }
        Self::create_internal(Some(target_uuid))
    }

    /// 自动选择本机可用物理 GPU（优先同时具备视频编码与外部显存共享能力的离散 GPU，不硬编码型号）。
    pub fn new_default() -> Result<Arc<Self>, GpuVulkanError> {
        Self::create_internal(None)
    }

    fn create_internal(target_uuid: Option<[u8; 16]>) -> Result<Arc<Self>, GpuVulkanError> {
        // SAFETY: 动态加载系统 `libvulkan.so.1`。
        let entry =
            unsafe { ash::Entry::load() }.map_err(|e| GpuVulkanError::Loader(e.to_string()))?;

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"pico-agent")
            .application_version(1)
            .engine_name(c"pico-rs")
            .engine_version(1)
            .api_version(vk::API_VERSION_1_3);
        let inst_ci = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: 若后续步骤失败，确保 `instance` 不会泄漏（在失败路径手动销毁）。
        let instance = unsafe { entry.create_instance(&inst_ci, None) }.map_err(|result| {
            GpuVulkanError::VkCall {
                op: "vkCreateInstance",
                result,
            }
        })?;

        let init_res = (|| -> Result<Self, GpuVulkanError> {
            let phys_devices =
                unsafe { instance.enumerate_physical_devices() }.map_err(|result| {
                    GpuVulkanError::VkCall {
                        op: "vkEnumeratePhysicalDevices",
                        result,
                    }
                })?;
            if phys_devices.is_empty() {
                return Err(GpuVulkanError::Unsupported(
                    "no available Vulkan physical device found on host".to_owned(),
                ));
            }

            let mut selected: Option<(vk::PhysicalDevice, [u8; 16], i32)> = None;
            for phys in phys_devices {
                let uuid = query_phys_device_uuid(&instance, phys);
                if let Some(want) = target_uuid {
                    if uuid == want {
                        selected = Some((phys, uuid, 100));
                        break;
                    }
                    continue;
                }
                let props = unsafe { instance.get_physical_device_properties(phys) };
                let exts = query_device_extension_names(&instance, phys);
                let mut score = 0i32;
                if props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU {
                    score += 50;
                } else if props.device_type == vk::PhysicalDeviceType::INTEGRATED_GPU {
                    score += 20;
                }
                if exts.contains("VK_KHR_video_encode_queue") {
                    score += 30;
                }
                if exts.contains("VK_EXT_external_memory_dma_buf") {
                    score += 10;
                }
                if selected.is_none_or(|(_, _, best)| score > best) {
                    selected = Some((phys, uuid, score));
                }
            }

            let (physical_device, device_uuid, _) =
                selected.ok_or(GpuVulkanError::DeviceUuidNotFound)?;
            let selected_props =
                unsafe { instance.get_physical_device_properties(physical_device) };
            let device_name = selected_props
                .device_name_as_c_str()
                .ok()
                .and_then(|c| c.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Vulkan GPU")
                .to_owned();

            let available_exts = query_device_extension_names(&instance, physical_device);

            // 查找通用 Graphics/Compute/Transfer 队列族与可选 Video Encode 队列族
            let qf_count = unsafe {
                instance.get_physical_device_queue_family_properties2_len(physical_device)
            };
            let mut qf_video = vec![vk::QueueFamilyVideoPropertiesKHR::default(); qf_count];
            let mut qf_props2: Vec<vk::QueueFamilyProperties2<'_>> = qf_video
                .iter_mut()
                .map(|vp| vk::QueueFamilyProperties2::default().push_next(vp))
                .collect();
            unsafe {
                instance
                    .get_physical_device_queue_family_properties2(physical_device, &mut qf_props2);
            }

            let mut gfx_compute_qf: Option<u32> = None;
            let mut video_enc_qf: Option<VideoQueueFamilyInfo> = None;

            for (idx, props2) in qf_props2.iter().enumerate() {
                let qprops = props2.queue_family_properties;
                if qprops.queue_count == 0 {
                    continue;
                }
                let flags = qprops.queue_flags;
                let has_compute = flags.contains(vk::QueueFlags::COMPUTE);
                let has_graphics = flags.contains(vk::QueueFlags::GRAPHICS);
                if has_compute && (gfx_compute_qf.is_none() || has_graphics) {
                    // 优先选择同时具备 GRAPHICS | COMPUTE 的主队列族
                    if gfx_compute_qf.is_none() || has_graphics {
                        gfx_compute_qf = Some(idx as u32);
                    }
                }
            }
            // 读取 `qf_video`（在 `qf_props2` 借用结束后读取）
            drop(qf_props2);
            let basic_qf_props =
                unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
            for (idx, (qprops, vprops)) in basic_qf_props.iter().zip(qf_video.iter()).enumerate() {
                if qprops.queue_count == 0 {
                    continue;
                }
                if qprops
                    .queue_flags
                    .contains(vk::QueueFlags::VIDEO_ENCODE_KHR)
                {
                    let ops = vprops.video_codec_operations;
                    let supports_h264 = ops.contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H264);
                    let supports_h265 = ops.contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H265);
                    if supports_h264 || supports_h265 {
                        let candidate = VideoQueueFamilyInfo {
                            family_index: idx as u32,
                            queue_count: qprops.queue_count,
                            supports_encode_h264: supports_h264,
                            supports_encode_h265: supports_h265,
                        };
                        let prefer = video_enc_qf.is_none_or(|prev| {
                            (usize::from(candidate.supports_encode_h264)
                                + usize::from(candidate.supports_encode_h265))
                                > (usize::from(prev.supports_encode_h264)
                                    + usize::from(prev.supports_encode_h265))
                        });
                        if prefer {
                            video_enc_qf = Some(candidate);
                        }
                    }
                }
            }

            let graphics_compute_queue_family = gfx_compute_qf.ok_or_else(|| {
                GpuVulkanError::Unsupported(
                    "physical device does not expose a COMPUTE queue family".to_owned(),
                )
            })?;

            // 按能力动态启用扩展（绝不强开 timelineSemaphore feature）
            let optional_exts: &[&CStr] = &[
                c"VK_KHR_external_memory_fd",
                c"VK_EXT_external_memory_dma_buf",
                c"VK_EXT_image_drm_format_modifier",
                c"VK_KHR_external_semaphore_fd",
                c"VK_KHR_video_queue",
                c"VK_KHR_video_encode_queue",
                c"VK_KHR_video_encode_h264",
                c"VK_KHR_video_encode_h265",
            ];
            let mut enabled_ext_ptrs = Vec::new();
            let mut enabled_extensions = BTreeSet::new();
            for &ext_cstr in optional_exts {
                if let Ok(name) = ext_cstr.to_str()
                    && available_exts.contains(name)
                {
                    enabled_ext_ptrs.push(ext_cstr.as_ptr());
                    enabled_extensions.insert(name.to_owned());
                }
            }

            let queue_priorities = [1.0f32];
            let mut queue_cis = vec![
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(graphics_compute_queue_family)
                    .queue_priorities(&queue_priorities),
            ];
            if let Some(vqf) = video_enc_qf
                && vqf.family_index != graphics_compute_queue_family
            {
                queue_cis.push(
                    vk::DeviceQueueCreateInfo::default()
                        .queue_family_index(vqf.family_index)
                        .queue_priorities(&queue_priorities),
                );
            }

            let mut sync2_supported = vk::PhysicalDeviceSynchronization2Features::default();
            let mut phys_features2 =
                vk::PhysicalDeviceFeatures2::default().push_next(&mut sync2_supported);
            unsafe {
                instance.get_physical_device_features2(physical_device, &mut phys_features2);
            }
            let mut sync2_enable = vk::PhysicalDeviceSynchronization2Features::default()
                .synchronization2(sync2_supported.synchronization2 != 0);

            let mut dev_ci = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queue_cis)
                .enabled_extension_names(&enabled_ext_ptrs);
            if sync2_supported.synchronization2 != 0 {
                dev_ci = dev_ci.push_next(&mut sync2_enable);
            }

            let device = unsafe { instance.create_device(physical_device, &dev_ci, None) }
                .map_err(|result| GpuVulkanError::VkCall {
                    op: "vkCreateDevice",
                    result,
                })?;

            let graphics_compute_queue =
                unsafe { device.get_device_queue(graphics_compute_queue_family, 0) };
            let video_encode_queue =
                video_enc_qf.map(|vqf| unsafe { device.get_device_queue(vqf.family_index, 0) });
            let mem_props =
                unsafe { instance.get_physical_device_memory_properties(physical_device) };

            let ext_mem_fd = enabled_extensions
                .contains("VK_KHR_external_memory_fd")
                .then(|| ash::khr::external_memory_fd::Device::new(&instance, &device));
            let ext_sem_fd = enabled_extensions
                .contains("VK_KHR_external_semaphore_fd")
                .then(|| ash::khr::external_semaphore_fd::Device::new(&instance, &device));
            let ext_drm_modifier = enabled_extensions
                .contains("VK_EXT_image_drm_format_modifier")
                .then(|| ash::ext::image_drm_format_modifier::Device::new(&instance, &device));

            let has_vk_video_base = enabled_extensions.contains("VK_KHR_video_queue")
                && enabled_extensions.contains("VK_KHR_video_encode_queue");
            let vq_inst =
                has_vk_video_base.then(|| ash::khr::video_queue::Instance::new(&entry, &instance));
            let vk_video_encode_h264 = vq_inst.as_ref().is_some_and(|vq| {
                video_enc_qf.is_some_and(|q| q.supports_encode_h264)
                    && enabled_extensions.contains("VK_KHR_video_encode_h264")
                    && probe_vk_video_encode_profile(
                        vq,
                        physical_device,
                        VideoCodecCapability::H264,
                    )
            });
            let has_vk_h265_base = vq_inst.is_some()
                && video_enc_qf.is_some_and(|q| q.supports_encode_h265)
                && enabled_extensions.contains("VK_KHR_video_encode_h265");
            let vk_video_encode_h265_8bit = has_vk_h265_base
                && vq_inst.as_ref().is_some_and(|vq| {
                    probe_vk_video_encode_profile(vq, physical_device, VideoCodecCapability::Hevc)
                });
            let vk_video_encode_h265_10bit = has_vk_h265_base
                && vq_inst.as_ref().is_some_and(|vq| {
                    probe_vk_video_encode_profile(
                        vq,
                        physical_device,
                        VideoCodecCapability::Hevc10Bit,
                    )
                });

            Ok(Self {
                _entry: entry,
                instance: instance.clone(),
                physical_device,
                device_uuid,
                device_name,
                device,
                graphics_compute_queue_family,
                graphics_compute_queue,
                graphics_compute_queue_lock: Mutex::new(()),
                video_encode_queue_family: video_enc_qf,
                video_encode_queue,
                video_encode_queue_lock: Mutex::new(()),
                mem_props,
                ext_mem_fd,
                ext_sem_fd,
                ext_drm_modifier,
                enabled_extensions,
                vk_video_encode_h264,
                vk_video_encode_h265_8bit,
                vk_video_encode_h265_10bit,
            })
        })();

        match init_res {
            Ok(ctx) => Ok(Arc::new(ctx)),
            Err(err) => {
                unsafe {
                    instance.destroy_instance(None);
                }
                Err(err)
            }
        }
    }

    pub fn instance(&self) -> &ash::Instance {
        &self.instance
    }

    pub fn physical_device(&self) -> vk::PhysicalDevice {
        self.physical_device
    }

    pub fn device(&self) -> &ash::Device {
        &self.device
    }

    pub const fn device_uuid(&self) -> [u8; 16] {
        self.device_uuid
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub const fn graphics_compute_queue_family(&self) -> u32 {
        self.graphics_compute_queue_family
    }

    pub const fn graphics_compute_queue(&self) -> vk::Queue {
        self.graphics_compute_queue
    }

    pub const fn video_encode_queue_family(&self) -> Option<VideoQueueFamilyInfo> {
        self.video_encode_queue_family
    }

    pub const fn video_encode_queue(&self) -> Option<vk::Queue> {
        self.video_encode_queue
    }

    /// 线程安全提交图形/计算队列命令缓冲（多屏桌面独立编码线程共享同一 `VulkanGpuContext` 时满足 Vulkan `VkQueue` 宿主同步规范）。
    ///
    /// # Safety
    /// 调用方须确保 `submits` 内引用的命令缓冲、信号量与 `fence` 均由当前 `VulkanGpuContext::device()` 创建且处于合法状态。
    pub unsafe fn submit_graphics_compute(
        &self,
        submits: &[vk::SubmitInfo<'_>],
        fence: vk::Fence,
    ) -> ash::prelude::VkResult<()> {
        let _guard = self
            .graphics_compute_queue_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unsafe {
            self.device
                .queue_submit(self.graphics_compute_queue, submits, fence)
        }
    }

    /// 线程安全提交视频编码队列命令缓冲（若编码队列与图形队列复用同一队列族，自动复用图形队列锁保证无并发提交冲突）。
    ///
    /// # Safety
    /// 调用方须确保 `submits` 内引用的命令缓冲、信号量与 `fence` 均由当前 `VulkanGpuContext::device()` 创建且处于合法状态。
    pub unsafe fn submit_video_encode(
        &self,
        submits: &[vk::SubmitInfo<'_>],
        fence: vk::Fence,
    ) -> ash::prelude::VkResult<()> {
        let Some(queue) = self.video_encode_queue else {
            return Err(vk::Result::ERROR_INITIALIZATION_FAILED);
        };
        let same_family = self
            .video_encode_queue_family
            .is_some_and(|vqf| vqf.family_index == self.graphics_compute_queue_family);
        let _guard = if same_family {
            self.graphics_compute_queue_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        } else {
            self.video_encode_queue_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        unsafe { self.device.queue_submit(queue, submits, fence) }
    }

    /// 线程安全等待图形/计算队列空闲（用于销毁或重建异步预处理引用到的资源前）。
    pub fn wait_graphics_compute_idle(&self) {
        let _guard = self
            .graphics_compute_queue_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unsafe {
            let _ = self.device.queue_wait_idle(self.graphics_compute_queue);
        }
    }

    /// 线程安全等待视频编码队列空闲（用于重建编码会话参数或销毁会话资源前）。
    pub fn wait_video_encode_idle(&self) {
        let Some(queue) = self.video_encode_queue else {
            return;
        };
        let same_family = self
            .video_encode_queue_family
            .is_some_and(|vqf| vqf.family_index == self.graphics_compute_queue_family);
        let _guard = if same_family {
            self.graphics_compute_queue_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        } else {
            self.video_encode_queue_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        unsafe {
            let _ = self.device.queue_wait_idle(queue);
        }
    }

    pub fn has_extension(&self, name: &str) -> bool {
        self.enabled_extensions.contains(name)
    }

    pub fn supports_opaque_fd(&self) -> bool {
        self.ext_mem_fd.is_some()
    }

    pub fn supports_dma_buf_modifier(&self) -> bool {
        self.ext_mem_fd.is_some()
            && self.ext_drm_modifier.is_some()
            && self
                .enabled_extensions
                .contains("VK_EXT_external_memory_dma_buf")
    }

    pub fn supports_sync_fd_semaphore(&self) -> bool {
        self.ext_sem_fd.is_some()
    }

    pub fn supports_vulkan_video_h264(&self) -> bool {
        self.vk_video_encode_h264
    }

    pub fn supports_vulkan_video_h265(&self) -> bool {
        self.vk_video_encode_h265_8bit
    }

    pub fn supports_vulkan_video_h265_10bit(&self) -> bool {
        self.vk_video_encode_h265_10bit
    }

    pub fn vulkan_video_encode_codecs(&self) -> Vec<VideoCodecCapability> {
        let mut codecs = Vec::with_capacity(3);
        if self.vk_video_encode_h264 {
            codecs.push(VideoCodecCapability::H264);
        }
        if self.vk_video_encode_h265_8bit {
            codecs.push(VideoCodecCapability::Hevc);
        }
        if self.vk_video_encode_h265_10bit {
            codecs.push(VideoCodecCapability::Hevc10Bit);
        }
        codecs
    }

    pub fn memory_properties(&self) -> &vk::PhysicalDeviceMemoryProperties {
        &self.mem_props
    }

    pub fn find_memory_type_index(
        &self,
        type_bits: u32,
        required_flags: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        let count = (self.mem_props.memory_type_count as usize).min(32);
        for (idx, mem_type) in self.mem_props.memory_types.iter().enumerate().take(count) {
            if (type_bits & (1u32 << idx)) != 0 && mem_type.property_flags.contains(required_flags)
            {
                return Some(idx as u32);
            }
        }
        None
    }

    /// 跨厂商查找指定格式和用途支持的单平面 DRM Format Modifier 列表（用于 OpenXR DMA-BUF 导出与 Wayland 抓屏缓冲分配）。
    pub fn query_exportable_dmabuf_modifiers(
        &self,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        preferred_modifiers: Option<&[u64]>,
    ) -> Vec<u64> {
        if !self.supports_dma_buf_modifier() {
            return Vec::new();
        }
        let mut mod_list_count = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fmt_props2 = vk::FormatProperties2::default().push_next(&mut mod_list_count);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                format,
                &mut fmt_props2,
            );
        }
        let count = mod_list_count.drm_format_modifier_count as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut props_vec = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut props_vec);
        let mut fmt_props2_fill = vk::FormatProperties2::default().push_next(&mut mod_list);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                format,
                &mut fmt_props2_fill,
            );
        }

        let mut required_features = vk::FormatFeatureFlags::SAMPLED_IMAGE
            | vk::FormatFeatureFlags::TRANSFER_SRC
            | vk::FormatFeatureFlags::TRANSFER_DST;
        if usage.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT) {
            required_features |= vk::FormatFeatureFlags::COLOR_ATTACHMENT;
        }
        if usage.contains(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT) {
            required_features |= vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT;
        }

        let mut candidates = Vec::new();
        for prop in &props_vec {
            if prop.drm_format_modifier_plane_count != 1 {
                continue;
            }
            if !prop
                .drm_format_modifier_tiling_features
                .contains(required_features)
            {
                continue;
            }
            let modifier = prop.drm_format_modifier;
            if let Some(allowed) = preferred_modifiers
                && !allowed.contains(&modifier)
            {
                continue;
            }

            // 验证该 modifier 在 DMA_BUF 外部内存下同时支持 EXPORTABLE 与 IMPORTABLE
            let mut ext_fmt = vk::PhysicalDeviceExternalImageFormatInfo::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                .drm_format_modifier(modifier)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let img_fmt_info = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(format)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(usage)
                .push_next(&mut ext_fmt)
                .push_next(&mut mod_info);

            let mut ext_out = vk::ExternalImageFormatProperties::default();
            let mut out_props = vk::ImageFormatProperties2::default().push_next(&mut ext_out);
            let rc = unsafe {
                self.instance.get_physical_device_image_format_properties2(
                    self.physical_device,
                    &img_fmt_info,
                    &mut out_props,
                )
            };
            if rc.is_ok() {
                let features = ext_out.external_memory_properties.external_memory_features;
                if features.contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
                    && features.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
                {
                    candidates.push(modifier);
                }
            }
        }
        candidates
    }

    /// 跨厂商查询指定格式支持单平面 DMA-BUF 零拷贝导入采样（`SAMPLED | TRANSFER_SRC` + `IMPORTABLE`）的
    /// DRM Format Modifier 列表（供 Tier 3 PipeWire `SPA_FORMAT_VIDEO_modifier` 协商使用）。
    pub fn query_importable_dmabuf_modifiers(&self, format: vk::Format) -> Vec<u64> {
        if !self.supports_dma_buf_modifier() {
            return Vec::new();
        }
        let mut mod_list_count = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fmt_props2 = vk::FormatProperties2::default().push_next(&mut mod_list_count);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                format,
                &mut fmt_props2,
            );
        }
        let count = mod_list_count.drm_format_modifier_count as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut props_vec = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut props_vec);
        let mut fmt_props2_fill = vk::FormatProperties2::default().push_next(&mut mod_list);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                format,
                &mut fmt_props2_fill,
            );
        }

        let usage = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC;
        let required_features =
            vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_SRC;

        let mut candidates = Vec::new();
        for prop in &props_vec {
            if prop.drm_format_modifier_plane_count != 1 {
                continue;
            }
            if !prop
                .drm_format_modifier_tiling_features
                .contains(required_features)
            {
                continue;
            }
            let modifier = prop.drm_format_modifier;
            let mut ext_fmt = vk::PhysicalDeviceExternalImageFormatInfo::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                .drm_format_modifier(modifier)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let img_fmt_info = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(format)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(usage)
                .push_next(&mut ext_fmt)
                .push_next(&mut mod_info);

            let mut ext_out = vk::ExternalImageFormatProperties::default();
            let mut out_props = vk::ImageFormatProperties2::default().push_next(&mut ext_out);
            let rc = unsafe {
                self.instance.get_physical_device_image_format_properties2(
                    self.physical_device,
                    &img_fmt_info,
                    &mut out_props,
                )
            };
            if rc.is_ok()
                && ext_out
                    .external_memory_properties
                    .external_memory_features
                    .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
            {
                candidates.push(modifier);
            }
        }
        candidates
    }

    /// 服务端单向分配跨厂商 OpenXR 3 槽（或指定槽位数）Vulkan Swapchain。
    ///
    /// - `sample_count == 1 && array_size == 1` 且物理设备/格式支持 DRM Modifier 时：
    ///   使用 `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` + `DMA_BUF_BIT_EXT` 导出；
    /// - MSAA (`sample_count > 1`)、多图层 (`array_size > 1`) 或不支持 DRM Modifier 时：
    ///   自动回退 `VK_IMAGE_TILING_OPTIMAL` + `OPAQUE_FD_BIT_KHR`。
    #[allow(clippy::too_many_arguments)]
    pub fn allocate_swapchain(
        self: &Arc<Self>,
        width: u32,
        height: u32,
        format: u32,
        array_size: u32,
        sample_count: u32,
        usage_flags: u64,
        slot_count: u32,
    ) -> Result<VulkanSwapchainImages, GpuVulkanError> {
        if width == 0 || height == 0 || array_size == 0 || sample_count == 0 || slot_count == 0 {
            return Err(GpuVulkanError::Unsupported(format!(
                "invalid swapchain dimensions or parameters: {width}x{height} array={array_size} samples={sample_count} slots={slot_count}"
            )));
        }
        let ext_mem_fd = self.ext_mem_fd.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "physical device does not enable VK_KHR_external_memory_fd".to_owned(),
            )
        })?;

        let vk_format = vk::Format::from_raw(format as i32);
        let vk_usage = map_xr_usage_to_vk_usage(usage_flags, format);
        let vk_samples = sample_count_to_vk_flags(sample_count)?;

        // 优先策略：单采样单图层且硬件支持单平面可导出 DRM Format Modifier -> DMA-BUF
        let drm_modifiers = if sample_count == 1 && array_size == 1 {
            self.query_exportable_dmabuf_modifiers(vk_format, vk_usage, None)
        } else {
            Vec::new()
        };

        struct PartialSlotsGuard<'a> {
            dev: &'a ash::Device,
            slots: Vec<VulkanSwapchainSlot>,
        }
        impl Drop for PartialSlotsGuard<'_> {
            fn drop(&mut self) {
                for slot in self.slots.drain(..).rev() {
                    // SAFETY: 半途失败时逆序释放已分配的 VkImageView、VkImage 与 VkDeviceMemory，OwnedFd 自动关闭。
                    unsafe {
                        for view in slot.layer_views {
                            self.dev.destroy_image_view(view, None);
                        }
                        self.dev.destroy_image(slot.image, None);
                        self.dev.free_memory(slot.memory, None);
                    }
                }
            }
        }

        let use_dmabuf = !drm_modifiers.is_empty();
        let mut guard = PartialSlotsGuard {
            dev: &self.device,
            slots: Vec::with_capacity(slot_count as usize),
        };

        for _ in 0..slot_count {
            let slot = if use_dmabuf {
                self.allocate_single_dmabuf_slot(
                    ext_mem_fd,
                    width,
                    height,
                    format,
                    vk_format,
                    vk_usage,
                    &drm_modifiers,
                )
                .or_else(|_| {
                    self.allocate_single_opaque_slot(
                        ext_mem_fd, width, height, format, vk_format, array_size, vk_samples,
                        vk_usage,
                    )
                })?
            } else {
                self.allocate_single_opaque_slot(
                    ext_mem_fd, width, height, format, vk_format, array_size, vk_samples, vk_usage,
                )?
            };
            guard.slots.push(slot);
        }

        let slots = std::mem::take(&mut guard.slots);
        let export_kind = slots
            .first()
            .map_or(SwapchainExportKind::OpaqueFd, |s| s.export_kind);

        Ok(VulkanSwapchainImages {
            ctx: Arc::clone(self),
            width,
            height,
            format,
            array_size,
            sample_count,
            export_kind,
            slots,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn allocate_single_dmabuf_slot(
        &self,
        ext_mem_fd: &ash::khr::external_memory_fd::Device,
        width: u32,
        height: u32,
        format_raw: u32,
        vk_format: vk::Format,
        vk_usage: vk::ImageUsageFlags,
        modifiers: &[u64],
    ) -> Result<VulkanSwapchainSlot, GpuVulkanError> {
        let ext_drm = self.ext_drm_modifier.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "VK_EXT_image_drm_format_modifier is not enabled".to_owned(),
            )
        })?;
        let mut ext_img_ci = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_list_ci =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers);
        let img_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk_usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_img_ci)
            .push_next(&mut mod_list_ci);

        let image = unsafe { self.device.create_image(&img_ci, None) }.map_err(|result| {
            GpuVulkanError::VkCall {
                op: "vkCreateImage(DRM_MODIFIER)",
                result,
            }
        })?;

        let cleanup_img = |dev: &ash::Device, img: vk::Image| unsafe {
            dev.destroy_image(img, None);
        };

        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let Some(mem_type_index) = self
            .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            cleanup_img(&self.device, image);
            return Err(GpuVulkanError::Unsupported(
                "no compatible Vulkan memory type found for DMA-BUF image".to_owned(),
            ));
        };

        let mut export_ai = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated_ai = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut export_ai)
            .push_next(&mut dedicated_ai);

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(result) => {
                cleanup_img(&self.device, image);
                return Err(GpuVulkanError::VkCall {
                    op: "vkAllocateMemory(DMA_BUF)",
                    result,
                });
            }
        };

        if let Err(result) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            cleanup_img(&self.device, image);
            unsafe {
                self.device.free_memory(memory, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkBindImageMemory(DMA_BUF)",
                result,
            });
        }

        let mut chosen_mod_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
        if let Err(result) = unsafe {
            ext_drm.get_image_drm_format_modifier_properties(image, &mut chosen_mod_props)
        } {
            cleanup_img(&self.device, image);
            unsafe {
                self.device.free_memory(memory, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkGetImageDrmFormatModifierPropertiesEXT",
                result,
            });
        }

        let subres = vk::ImageSubresource {
            aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
            mip_level: 0,
            array_layer: 0,
        };
        let layout = unsafe { self.device.get_image_subresource_layout(image, subres) };
        let row_pitch = u32::try_from(layout.row_pitch).unwrap_or(width.saturating_mul(4));

        let get_fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let raw_fd = match unsafe { ext_mem_fd.get_memory_fd(&get_fd_info) } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                cleanup_img(&self.device, image);
                unsafe {
                    self.device.free_memory(memory, None);
                }
                return Err(GpuVulkanError::Unsupported(
                    "vkGetMemoryFdKHR(DMA_BUF) returned negative FD".to_owned(),
                ));
            }
            Err(result) => {
                cleanup_img(&self.device, image);
                unsafe {
                    self.device.free_memory(memory, None);
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkGetMemoryFdKHR(DMA_BUF)",
                    result,
                });
            }
        };

        // SAFETY: `raw_fd >= 0` 刚由 Vulkan 驱动导出，所有权归本结构托管。
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let modifier = chosen_mod_props.drm_format_modifier;
        let layer_views = if !vk_usage.contains(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT) {
            match create_2d_layer_image_views(&self.device, image, vk_format, 1) {
                Ok(views) => views,
                Err(err) => {
                    cleanup_img(&self.device, image);
                    unsafe {
                        self.device.free_memory(memory, None);
                    }
                    return Err(err);
                }
            }
        } else {
            Vec::new()
        };

        Ok(VulkanSwapchainSlot {
            image,
            memory,
            layer_views,
            fd,
            desc: ImportedGpuImageDesc {
                width,
                height,
                format: format_raw,
                memory_size: reqs.size,
                row_pitch,
                drm_format_modifier: Some(modifier),
            },
            plane_offset: layout.offset as u32,
            export_kind: SwapchainExportKind::DmaBuf { modifier },
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn allocate_single_opaque_slot(
        &self,
        ext_mem_fd: &ash::khr::external_memory_fd::Device,
        width: u32,
        height: u32,
        format_raw: u32,
        vk_format: vk::Format,
        array_size: u32,
        vk_samples: vk::SampleCountFlags,
        vk_usage: vk::ImageUsageFlags,
    ) -> Result<VulkanSwapchainSlot, GpuVulkanError> {
        let mut ext_img_ci = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let img_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(array_size)
            .samples(vk_samples)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk_usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_img_ci);

        let image = unsafe { self.device.create_image(&img_ci, None) }.map_err(|result| {
            GpuVulkanError::VkCall {
                op: "vkCreateImage(OPAQUE_FD)",
                result,
            }
        })?;

        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let Some(mem_type_index) = self
            .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            unsafe {
                self.device.destroy_image(image, None);
            }
            return Err(GpuVulkanError::Unsupported(
                "no compatible Vulkan memory type found for OPAQUE_FD image".to_owned(),
            ));
        };

        let mut export_ai = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let mut dedicated_ai = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut export_ai)
            .push_next(&mut dedicated_ai);

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(result) => {
                unsafe {
                    self.device.destroy_image(image, None);
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkAllocateMemory(OPAQUE_FD)",
                    result,
                });
            }
        };

        if let Err(result) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkBindImageMemory(OPAQUE_FD)",
                result,
            });
        }

        let get_fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let raw_fd = match unsafe { ext_mem_fd.get_memory_fd(&get_fd_info) } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(GpuVulkanError::Unsupported(
                    "vkGetMemoryFdKHR(OPAQUE_FD) returned negative FD".to_owned(),
                ));
            }
            Err(result) => {
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkGetMemoryFdKHR(OPAQUE_FD)",
                    result,
                });
            }
        };

        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let layer_views = if !vk_usage.contains(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT) {
            match create_2d_layer_image_views(&self.device, image, vk_format, array_size) {
                Ok(views) => views,
                Err(err) => {
                    unsafe {
                        self.device.destroy_image(image, None);
                        self.device.free_memory(memory, None);
                    }
                    return Err(err);
                }
            }
        } else {
            Vec::new()
        };
        Ok(VulkanSwapchainSlot {
            image,
            memory,
            layer_views,
            fd,
            desc: ImportedGpuImageDesc {
                width,
                height,
                format: format_raw,
                memory_size: reqs.size,
                row_pitch: width.saturating_mul(4),
                drm_format_modifier: None,
            },
            plane_offset: 0,
            export_kind: SwapchainExportKind::OpaqueFd,
        })
    }

    /// 供 Wayland 零拷贝抓屏分配带指定 DRM format/modifier 候选列表的可导出 DMA-BUF `VkImage`。
    pub fn allocate_exportable_dmabuf_image(
        self: &Arc<Self>,
        width: u32,
        height: u32,
        vk_format: vk::Format,
        allowed_modifiers: &[u64],
    ) -> Result<ExportedDmaBufImage, GpuVulkanError> {
        let ext_mem_fd = self.ext_mem_fd.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "physical device does not enable VK_KHR_external_memory_fd".to_owned(),
            )
        })?;
        let usage = vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::COLOR_ATTACHMENT;

        let filter = if allowed_modifiers.is_empty() {
            None
        } else {
            Some(allowed_modifiers)
        };
        let mut candidates = self.query_exportable_dmabuf_modifiers(vk_format, usage, filter);
        if candidates.is_empty() && filter.is_some() {
            // 部分合成器仅通告 LINEAR (0) 或未限定修饰符，尝试按无过滤再交集一次
            let all_gpu_mods = self.query_exportable_dmabuf_modifiers(vk_format, usage, None);
            candidates = all_gpu_mods
                .into_iter()
                .filter(|m| allowed_modifiers.contains(m))
                .collect();
        }
        if candidates.is_empty() {
            return Err(GpuVulkanError::Unsupported(format!(
                "no common single-plane DMA-BUF modifier between GPU and compositor for format {vk_format:?}"
            )));
        }
        let slot = self.allocate_single_dmabuf_slot(
            ext_mem_fd,
            width,
            height,
            vk_format.as_raw() as u32,
            vk_format,
            usage,
            &candidates,
        )?;
        let modifier = slot.desc.drm_format_modifier.unwrap_or(0);
        let view = match slot.layer_views.into_iter().next() {
            Some(v) => v,
            None => match create_2d_layer_image_views(&self.device, slot.image, vk_format, 1) {
                Ok(mut views) => views.remove(0),
                Err(err) => {
                    unsafe {
                        self.device.destroy_image(slot.image, None);
                        self.device.free_memory(slot.memory, None);
                    }
                    return Err(err);
                }
            },
        };
        Ok(ExportedDmaBufImage {
            ctx: Arc::clone(self),
            image: slot.image,
            memory: slot.memory,
            view,
            fd: slot.fd,
            width,
            height,
            vk_format,
            modifier,
            row_pitch: slot.desc.row_pitch,
            offset: slot.plane_offset,
            memory_size: slot.desc.memory_size,
        })
    }

    /// 导入外部 `DMA-BUF` FD（如 PipeWire `SPA_DATA_DmaBuf` 桌面帧）为只读采样的 `VkImage`。
    #[allow(clippy::too_many_arguments)]
    pub fn import_dmabuf_image(
        self: &Arc<Self>,
        dmabuf_fd: OwnedFd,
        width: u32,
        height: u32,
        vk_format: vk::Format,
        modifier: u64,
        row_pitch: u32,
        offset: u32,
    ) -> Result<ImportedExternalVkImage, GpuVulkanError> {
        let ext_mem_fd = self.ext_mem_fd.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "physical device does not enable VK_KHR_external_memory_fd".to_owned(),
            )
        })?;
        let plane_layout = vk::SubresourceLayout {
            offset: u64::from(offset),
            size: 0,
            row_pitch: u64::from(row_pitch),
            array_pitch: 0,
            depth_pitch: 0,
        };
        let layouts = [plane_layout];
        let mut drm_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&layouts);
        let mut ext_img_ci = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let img_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_img_ci)
            .push_next(&mut drm_explicit);

        let image = unsafe { self.device.create_image(&img_ci, None) }.map_err(|result| {
            GpuVulkanError::VkCall {
                op: "vkCreateImage(import DMA-BUF)",
                result,
            }
        })?;

        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        if let Err(result) = unsafe {
            ext_mem_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                dmabuf_fd.as_raw_fd(),
                &mut fd_props,
            )
        } {
            unsafe {
                self.device.destroy_image(image, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkGetMemoryFdPropertiesKHR",
                result,
            });
        }

        let effective_bits = reqs.memory_type_bits & fd_props.memory_type_bits;
        let Some(mem_type_index) = self
            .find_memory_type_index(effective_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.find_memory_type_index(effective_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            unsafe {
                self.device.destroy_image(image, None);
            }
            return Err(GpuVulkanError::Unsupported(
                "empty memory type intersection for DMA-BUF import".to_owned(),
            ));
        };

        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(dmabuf_fd.as_raw_fd());
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut import_fd)
            .push_next(&mut dedicated);

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(m) => {
                // `vkAllocateMemory` 成功导入后驱动接管 FD 所有权
                let _ = dmabuf_fd.into_raw_fd();
                m
            }
            Err(result) => {
                unsafe {
                    self.device.destroy_image(image, None);
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkAllocateMemory(import DMA-BUF)",
                    result,
                });
            }
        };

        if let Err(result) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(GpuVulkanError::VkCall {
                op: "vkBindImageMemory(import DMA-BUF)",
                result,
            });
        }

        let view = match create_2d_layer_image_views(&self.device, image, vk_format, 1) {
            Ok(mut views) => views.remove(0),
            Err(err) => {
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(err);
            }
        };

        Ok(ImportedExternalVkImage {
            ctx: Arc::clone(self),
            image,
            memory,
            view,
            width,
            height,
            vk_format,
        })
    }

    /// 通过 `VK_KHR_external_semaphore_fd` 将客户端经 `SCM_RIGHTS` 发来的 `SYNC_FD` 导入为临时二值 `VkSemaphore`。
    ///
    /// - 成功后驱动接管 `sync_fd` 所有权，调用方须在 GPU 队列 wait 提交完成后销毁该 `VkSemaphore`；
    /// - 失败时 `sync_fd` 随作用域自动关闭，零 FD 泄漏。
    pub fn import_sync_fd_semaphore(
        &self,
        sync_fd: OwnedFd,
    ) -> Result<vk::Semaphore, GpuVulkanError> {
        let ext_sem_fd = self.ext_sem_fd.as_ref().ok_or_else(|| {
            GpuVulkanError::Unsupported(
                "physical device does not enable VK_KHR_external_semaphore_fd".to_owned(),
            )
        })?;
        let sem_ci = vk::SemaphoreCreateInfo::default();
        let semaphore =
            unsafe { self.device.create_semaphore(&sem_ci, None) }.map_err(|result| {
                GpuVulkanError::VkCall {
                    op: "vkCreateSemaphore(SYNC_FD import)",
                    result,
                }
            })?;

        let import_info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(semaphore)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
            .fd(sync_fd.as_raw_fd());

        match unsafe { ext_sem_fd.import_semaphore_fd(&import_info) } {
            Ok(()) => {
                // Vulkan 规范：导入成功后驱动接管 `sync_fd` 所有权。
                let _ = sync_fd.into_raw_fd();
                Ok(semaphore)
            }
            Err(result) => {
                unsafe {
                    self.device.destroy_semaphore(semaphore, None);
                }
                Err(GpuVulkanError::VkCall {
                    op: "vkImportSemaphoreFdKHR(SYNC_FD)",
                    result,
                })
            }
        }
    }
}

impl Drop for VulkanGpuContext {
    fn drop(&mut self) {
        // SAFETY: 按逆序先等待设备空闲并销毁逻辑设备，再销毁实例。
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapchainExportKind {
    DmaBuf { modifier: u64 },
    OpaqueFd,
}

pub struct VulkanSwapchainSlot {
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub layer_views: Vec<vk::ImageView>,
    pub fd: OwnedFd,
    pub desc: ImportedGpuImageDesc,
    pub plane_offset: u32,
    pub export_kind: SwapchainExportKind,
}

impl fmt::Debug for VulkanSwapchainSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanSwapchainSlot")
            .field("desc", &self.desc)
            .field("export_kind", &self.export_kind)
            .finish()
    }
}

/// 服务端独占持有的跨厂商 3 槽 Vulkan Swapchain 图像集合（`Drop` 时自动释放全部 `VkImage`/`VkDeviceMemory` 与 FD）。
pub struct VulkanSwapchainImages {
    ctx: Arc<VulkanGpuContext>,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub array_size: u32,
    pub sample_count: u32,
    pub export_kind: SwapchainExportKind,
    slots: Vec<VulkanSwapchainSlot>,
}

impl fmt::Debug for VulkanSwapchainImages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanSwapchainImages")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .field("array_size", &self.array_size)
            .field("sample_count", &self.sample_count)
            .field("export_kind", &self.export_kind)
            .field("slot_count", &self.slots.len())
            .finish()
    }
}

impl VulkanSwapchainImages {
    pub fn context(&self) -> &Arc<VulkanGpuContext> {
        &self.ctx
    }

    pub fn slots(&self) -> &[VulkanSwapchainSlot] {
        &self.slots
    }

    pub fn slot_image(&self, slot_index: u32) -> Option<vk::Image> {
        self.slots.get(slot_index as usize).map(|s| s.image)
    }

    pub fn slot_image_view(&self, slot_index: u32, array_layer: u32) -> Option<vk::ImageView> {
        self.slots
            .get(slot_index as usize)
            .and_then(|s| s.layer_views.get(array_layer as usize))
            .copied()
    }

    pub fn to_wire_backing(&self) -> SwapchainBacking {
        SwapchainBacking::ImportedGpuImages {
            images: self.slots.iter().map(|s| s.desc.clone()).collect(),
            has_sync_semaphore: false,
        }
    }

    /// 复制所有槽位 FD（带 `O_CLOEXEC`）用于经 `SCM_RIGHTS` 下发给 `pico-openxr` 客户端导入。
    pub fn dup_client_fds(&self) -> Result<Vec<OwnedFd>, std::io::Error> {
        let mut out = Vec::with_capacity(self.slots.len());
        for slot in &self.slots {
            let dup_raw = unsafe { libc::fcntl(slot.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            out.push(unsafe { OwnedFd::from_raw_fd(dup_raw) });
        }
        Ok(out)
    }
}

impl Drop for VulkanSwapchainImages {
    fn drop(&mut self) {
        let dev = self.ctx.device();
        for slot in &self.slots {
            unsafe {
                for &view in &slot.layer_views {
                    dev.destroy_image_view(view, None);
                }
                dev.destroy_image(slot.image, None);
                dev.free_memory(slot.memory, None);
            }
        }
    }
}

/// 供 Wayland 零拷贝抓屏使用的单张可导出 DMA-BUF `VkImage`（`Drop` 自动释放视图、显存与 FD）。
pub struct ExportedDmaBufImage {
    ctx: Arc<VulkanGpuContext>,
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub vk_format: vk::Format,
    pub modifier: u64,
    pub row_pitch: u32,
    pub offset: u32,
    pub memory_size: u64,
}

impl ExportedDmaBufImage {
    pub fn context(&self) -> &Arc<VulkanGpuContext> {
        &self.ctx
    }

    pub fn dup_dmabuf_fd(&self) -> Result<OwnedFd, std::io::Error> {
        let dup_raw = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(dup_raw) })
    }
}

impl Drop for ExportedDmaBufImage {
    fn drop(&mut self) {
        let dev = self.ctx.device();
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

/// 从外部 DMA-BUF 导入的 `VkImage`（如 PipeWire `SPA_DATA_DmaBuf` 帧）。
pub struct ImportedExternalVkImage {
    ctx: Arc<VulkanGpuContext>,
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub width: u32,
    pub height: u32,
    pub vk_format: vk::Format,
}

impl Drop for ImportedExternalVkImage {
    fn drop(&mut self) {
        let dev = self.ctx.device();
        unsafe {
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

fn create_2d_layer_image_views(
    dev: &ash::Device,
    image: vk::Image,
    format: vk::Format,
    array_layers: u32,
) -> Result<Vec<vk::ImageView>, GpuVulkanError> {
    let mut views = Vec::with_capacity(array_layers as usize);
    for layer in 0..array_layers {
        let view_ci = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: layer,
                layer_count: 1,
            });
        match unsafe { dev.create_image_view(&view_ci, None) } {
            Ok(v) => views.push(v),
            Err(result) => {
                unsafe {
                    for v in views {
                        dev.destroy_image_view(v, None);
                    }
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkCreateImageView(cached_2d_layer)",
                    result,
                });
            }
        }
    }
    Ok(views)
}

fn query_phys_device_uuid(instance: &ash::Instance, phys: vk::PhysicalDevice) -> [u8; 16] {
    let mut id_props = vk::PhysicalDeviceIDProperties::default();
    let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
    unsafe {
        instance.get_physical_device_properties2(phys, &mut props2);
    }
    id_props.device_uuid
}

fn query_device_extension_names(
    instance: &ash::Instance,
    phys: vk::PhysicalDevice,
) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    if let Ok(exts) = unsafe { instance.enumerate_device_extension_properties(phys) } {
        for ext in exts {
            if let Ok(cstr) = ext.extension_name_as_c_str()
                && let Ok(name) = cstr.to_str()
            {
                set.insert(name.to_owned());
            }
        }
    }
    set
}

pub fn map_xr_usage_to_vk_usage(xr_usage_flags: u64, format: u32) -> vk::ImageUsageFlags {
    let mut vk_usage = vk::ImageUsageFlags::TRANSFER_SRC
        | vk::ImageUsageFlags::TRANSFER_DST
        | vk::ImageUsageFlags::SAMPLED;
    let is_depth = matches!(format, 126 | 129 | 130);
    if is_depth || (xr_usage_flags & 0x02) != 0 {
        vk_usage |= vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT;
    } else {
        vk_usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
    }
    vk_usage
}

fn sample_count_to_vk_flags(samples: u32) -> Result<vk::SampleCountFlags, GpuVulkanError> {
    match samples {
        1 => Ok(vk::SampleCountFlags::TYPE_1),
        2 => Ok(vk::SampleCountFlags::TYPE_2),
        4 => Ok(vk::SampleCountFlags::TYPE_4),
        8 => Ok(vk::SampleCountFlags::TYPE_8),
        16 => Ok(vk::SampleCountFlags::TYPE_16),
        other => Err(GpuVulkanError::Unsupported(format!(
            "unsupported Vulkan sample_count: {other}"
        ))),
    }
}

/// 针对单个 Vulkan Video 编码 Profile（H.264 8-bit / HEVC 8-bit Main / HEVC 10-bit Main10）
/// 调用 `vkGetPhysicalDeviceVideoCapabilitiesKHR` 及 `vkGetPhysicalDeviceVideoFormatPropertiesKHR`
/// 核验该 Profile 及其对应的 8-bit NV12 / 10-bit P010 SRC 与 DPB 图像格式真实可用，
/// 确保探测结论与 `VulkanVideoBackend::new` 严格一致。
pub(crate) fn probe_vk_video_encode_profile(
    vq_inst: &ash::khr::video_queue::Instance,
    phys: vk::PhysicalDevice,
    codec: VideoCodecCapability,
) -> bool {
    let (codec_op, bit_depth, expected_fmt) = match codec {
        VideoCodecCapability::H264 => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H264,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
        ),
        VideoCodecCapability::Hevc => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
        ),
        VideoCodecCapability::Hevc10Bit => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_10,
            vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
        ),
    };

    const TUNING_CANDIDATES: [vk::VideoEncodeTuningModeKHR; 3] = [
        vk::VideoEncodeTuningModeKHR::ULTRA_LOW_LATENCY,
        vk::VideoEncodeTuningModeKHR::LOW_LATENCY,
        vk::VideoEncodeTuningModeKHR::DEFAULT,
    ];

    for tuning_mode in TUNING_CANDIDATES {
        let mut usage_info = vk::VideoEncodeUsageInfoKHR::default()
            .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
            .video_content_hints(vk::VideoEncodeContentFlagsKHR::DEFAULT)
            .tuning_mode(tuning_mode);

        let mut h264_prof = vk::VideoEncodeH264ProfileInfoKHR::default()
            .std_profile_idc(vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN);
        let mut h265_prof = vk::VideoEncodeH265ProfileInfoKHR::default().std_profile_idc(
            if codec == VideoCodecCapability::Hevc10Bit {
                vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10
            } else {
                vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN
            },
        );

        let mut profile = vk::VideoProfileInfoKHR::default()
            .video_codec_operation(codec_op)
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
            .luma_bit_depth(bit_depth)
            .chroma_bit_depth(bit_depth)
            .push_next(&mut usage_info);
        match codec {
            VideoCodecCapability::H264 => {
                profile = profile.push_next(&mut h264_prof);
            }
            VideoCodecCapability::Hevc | VideoCodecCapability::Hevc10Bit => {
                profile = profile.push_next(&mut h265_prof);
            }
        }

        let mut enc_caps = vk::VideoEncodeCapabilitiesKHR::default();
        let mut h264_caps = vk::VideoEncodeH264CapabilitiesKHR::default();
        let mut h265_caps = vk::VideoEncodeH265CapabilitiesKHR::default();
        let mut video_caps = vk::VideoCapabilitiesKHR::default().push_next(&mut enc_caps);
        match codec {
            VideoCodecCapability::H264 => {
                video_caps = video_caps.push_next(&mut h264_caps);
            }
            VideoCodecCapability::Hevc | VideoCodecCapability::Hevc10Bit => {
                video_caps = video_caps.push_next(&mut h265_caps);
            }
        }

        // SAFETY: `phys` 与 `profile` / `video_caps` 指针在本次调用期间有效且 pNext 链完整。
        let cap_rc = unsafe {
            (vq_inst.fp().get_physical_device_video_capabilities_khr)(
                phys,
                &profile,
                &mut video_caps,
            )
        };
        if cap_rc != vk::Result::SUCCESS {
            continue;
        }

        // 同时核验 SRC 与 DPB 图像格式，确保与 `VulkanVideoBackend::new` 真实可用能力严格一致。
        let profiles_slice = [profile];
        let mut formats_ok = true;
        for usage in [
            vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR,
            vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
        ] {
            let mut profile_list = vk::VideoProfileListInfoKHR::default().profiles(&profiles_slice);
            let fmt_info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
                .image_usage(usage)
                .push_next(&mut profile_list);
            let mut count = 0u32;
            let rc1 = unsafe {
                (vq_inst.fp().get_physical_device_video_format_properties_khr)(
                    phys,
                    &fmt_info,
                    &mut count,
                    ptr::null_mut(),
                )
            };
            if rc1 != vk::Result::SUCCESS || count == 0 {
                formats_ok = false;
                break;
            }
            let mut props = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
            let rc2 = unsafe {
                (vq_inst.fp().get_physical_device_video_format_properties_khr)(
                    phys,
                    &fmt_info,
                    &mut count,
                    props.as_mut_ptr(),
                )
            };
            if rc2 != vk::Result::SUCCESS || !props.iter().any(|p| p.format == expected_fmt) {
                formats_ok = false;
                break;
            }
        }
        if formats_ok {
            return true;
        }
    }

    false
}
