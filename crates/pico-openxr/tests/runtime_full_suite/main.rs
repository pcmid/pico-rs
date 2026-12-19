//! `pico-openxr` 综合自测套件：
//! - C ABI 结构体校验、空指针/非法句柄拦截、`catch_unwind` 防护；
//! - `RenderIpcClient::call` 服务端全错误码与断连零吞错映射；
//! - `PICOTRK2` 同源 `MonotonicNs` `±100ms` 钳制位姿外推、立体视图合成与 `timespec` 双向无损转换；
//! - 全部 6 套主流手柄 Profile（含 PICO 4 / PICO Neo 3 / Touch / Index / Vive / WMR / Simple）映射与触觉反馈；
//! - 26 关节手势追踪（含相邻帧线速度/角速度）与眼动追踪全链路；
//! - `XR_KHR_vulkan_enable` / `XR_KHR_vulkan_enable2` 扩展去重注入与模拟设备创建校验。

mod abi_and_extrapolation;
mod controller_profiles;
mod hand_and_eye_tracking;
mod hand_extrapolation;
mod harness;
mod resolution_and_floor_space;
mod swapchain_and_frame_loop;
mod vulkan_binding;
