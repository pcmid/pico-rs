//! 统一 GPU 预处理管线 `FramePreprocessPass`（单一 Vulkan Compute Dispatch）。
//!
//! - 运行时直接加载由本机 `glslc` 编译并经 `spirv-val` 校验的 SPIR-V 字节码（零运行时着色器编译 crate）；
//! - 支持接入 OpenXR 投影层（GPU 侧先经 `VK_KHR_external_semaphore_fd` 导入并等待客户端 `SYNC_FD` 再读源图）
//!   与桌面采集帧（DMA-BUF 零拷贝或内存上传兜底）；
//! - 单次 Compute Dispatch 同时完成裁剪 / 双目 SBS 拼接、双线性缩放与 RGBA/BGRA -> BT.709 NV12 / P010 色彩转换；
//! - 支持热更新目标输出分辨率与像素格式（支撑物理屏无损串流切分辨率，绝不触碰宿主物理显示输出）。

mod et_aadt;
mod pass;
mod submit;
mod submit_steps;
mod transfer;
mod types;
mod vulkan_helpers;

const SHADER_NV12_SPV: &[u8] = include_bytes!("shaders/frame_preprocess_nv12.spv");
const SHADER_P010_SPV: &[u8] = include_bytes!("shaders/frame_preprocess_p010.spv");

pub use et_aadt::{et_aadt_grid_coord, forward_et_aadt_mesh_1d, invert_et_aadt_mesh_1d};
pub use pass::FramePreprocessPass;
pub use types::{
    PendingPreprocessSubmit, PreprocessError, PreprocessInputSource, PreprocessOutputFormat,
    PreprocessSourceRect, PreprocessTextureViewDesc, PreprocessWarpConfig, UploadedCpuImage,
    VideoColorRange, VideoPlaneCopyTarget,
};

#[cfg(test)]
mod tests;
