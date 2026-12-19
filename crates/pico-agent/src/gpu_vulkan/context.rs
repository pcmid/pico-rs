use std::collections::BTreeSet;
use std::ffi::CStr;
use std::fmt;
use std::sync::{Arc, Mutex};

use ash::vk;
use pico_ipc::control::VideoCodecCapability;
use pico_ipc::render::RenderRpcError;

use super::helpers::{
    probe_vk_video_encode_profile, query_device_extension_names, query_phys_device_uuid,
};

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
    pub(super) instance: ash::Instance,
    pub(super) physical_device: vk::PhysicalDevice,
    device_uuid: [u8; 16],
    device_name: String,
    pub(super) device: ash::Device,
    graphics_compute_queue_family: u32,
    graphics_compute_queue: vk::Queue,
    graphics_compute_queue_lock: Mutex<()>,
    video_encode_queue_family: Option<VideoQueueFamilyInfo>,
    video_encode_queue: Option<vk::Queue>,
    video_encode_queue_lock: Mutex<()>,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    pub(super) ext_mem_fd: Option<ash::khr::external_memory_fd::Device>,
    pub(super) ext_sem_fd: Option<ash::khr::external_semaphore_fd::Device>,
    pub(super) ext_drm_modifier: Option<ash::ext::image_drm_format_modifier::Device>,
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
