//! 跨厂商 Vulkan 外部显存上下文、3 槽 OpenXR Swapchain 分配器与外部信号量 `SYNC_FD` 同步支撑。
//!
//! 设计红线：
//! - 严禁按显卡型号或厂商硬编码，全部能力经 Vulkan 扩展与 `vkGetPhysicalDevice*` 动态探测；
//! - OpenXR Swapchain 在 `sample_count == 1 && array_size == 1` 且物理设备/格式支持时优先采用
//!   `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` + `VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT`；
//!   遇 MSAA、多图层或设备不支持 DRM Modifier 时自动回退 `VK_IMAGE_TILING_OPTIMAL` + `OPAQUE_FD_BIT_KHR`；
//! - 不强开 Vulkan 1.2 `timelineSemaphore` feature，帧同步统一使用二值信号量与 `SYNC_FD`。

mod context;
mod external_memory;
mod helpers;
mod swapchain;

pub use context::{GpuVulkanError, VideoQueueFamilyInfo, VulkanGpuContext};
pub use external_memory::{
    ExportedDmaBufImage, ImportedExternalVkImage, SwapchainExportKind, VulkanSwapchainImages,
    VulkanSwapchainSlot,
};
pub use helpers::map_xr_usage_to_vk_usage;
pub(crate) use helpers::probe_vk_video_encode_profile;
