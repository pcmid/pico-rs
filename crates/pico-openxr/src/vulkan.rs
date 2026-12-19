//! `XR_KHR_vulkan_enable` / `XR_KHR_vulkan_enable2` 扩展注入、Vulkan 设备查询与服务端单向 FD 导入。
//!
//! 架构硬红线：
//! - 仅从 `pico-agent` 服务端接收经 `SCM_RIGHTS` 下发的图像/信号量 FD 并导入；
//! - 绝不包含任何客户端本地分配再导出（`VkExportMemoryAllocateInfo` / `vkGetMemoryFdKHR`）代码；
//! - 任何导入失败或销毁时确保 100% 关闭所有 FD 且零重复关闭（仅在 Vulkan 导入返回 `VK_SUCCESS` 后移交 FD 所有权）。

mod instance_device;
mod raw_ffi;
mod swapchain_import;
mod sync;

pub use self::instance_device::{
    SessionVulkanContext, VulkanLibrary, create_vulkan_device_injected,
    create_vulkan_instance_injected, merge_vulkan_extensions, query_physical_device_uuid,
    select_vulkan_physical_device,
};
pub use self::raw_ffi::{
    REQUIRED_VK_DEVICE_EXTENSIONS, REQUIRED_VK_DEVICE_EXTENSIONS_STR,
    REQUIRED_VK_INSTANCE_EXTENSIONS, REQUIRED_VK_INSTANCE_EXTENSIONS_STR, VK_SUCCESS, VkBuffer,
    VkDeviceCreateInfoRaw, VkDeviceMemory, VkDeviceSize, VkExtensionPropertiesRaw, VkFence,
    VkInstanceCreateInfoRaw, VkQueue, VkSemaphore, default_vulkan_graphics_requirements,
};
pub(crate) use self::swapchain_import::{
    ImportedSwapchainBacking, import_server_swapchain_backing,
};
pub use self::sync::SessionVulkanSync;
