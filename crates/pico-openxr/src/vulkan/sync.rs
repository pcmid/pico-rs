use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::mem::transmute;
use std::os::unix::io::OwnedFd;
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};

use openxr_sys::Result as XrResult;
use openxr_sys::platform::VkDevice;

use super::instance_device::SessionVulkanContext;
use super::raw_ffi::{
    PfnVkCreateFence, PfnVkCreateSemaphore, PfnVkDestroyFence, PfnVkDestroySemaphore,
    PfnVkGetDeviceProcAddr, PfnVkGetDeviceQueue, PfnVkGetSemaphoreFdKHR, PfnVkQueueSubmit,
    PfnVkResetFences, PfnVkWaitForFences, VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT_KHR,
    VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO, VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
    VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR,
    VK_STRUCTURE_TYPE_SUBMIT_INFO, VK_SUCCESS, VkExportSemaphoreCreateInfo, VkFence,
    VkFenceCreateInfo, VkQueue, VkSemaphore, VkSemaphoreCreateInfo, VkSemaphoreGetFdInfoKHR,
    VkSubmitInfo,
};

const SYNC_FENCE_WAIT_TIMEOUT_NS: u64 = 2_000_000_000;

/// 进程级按 `VkQueue` 句柄细粒度互斥表：确保多会话/多线程共享同一 `VkQueue` 时在 `xrEndFrame` 内严格串行提交。
fn vk_queue_mutex(queue: VkQueue) -> Arc<Mutex<()>> {
    static TABLE: OnceLock<Mutex<HashMap<usize, Arc<Mutex<()>>>>> = OnceLock::new();
    let table = TABLE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(queue as usize)
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// 会话级每帧 `VkQueue SYNC_FD` 异步导出器（仅使用二值 `VkSemaphore` + 设备级 `VkFence`，不阻塞游戏线程、不强开 `timelineSemaphore`）。
///
/// 严格遵守 OpenXR `XR_KHR_vulkan_enable` / `XR_KHR_vulkan_enable2` 并发规范：
/// - **仅在 `xrEndFrame`** 中经进程级 `VkQueue` 互斥锁向 `self.queue` 提交信号量与槽位 `VkFence`；
/// - `xrDestroySession` / `xrDestroyInstance`（`Drop`）**绝不调用 `vkQueueWaitIdle` 触碰宿主 `VkQueue`**，
///   仅在 `VkDevice` 上对已提交过的私有 `VkFence` 执行 `vkWaitForFences` 后安全销毁信号量与栅栏。
pub struct SessionVulkanSync {
    device: VkDevice,
    queue: VkQueue,
    queue_lock: Arc<Mutex<()>>,
    semaphores: [VkSemaphore; 4],
    fences: [VkFence; 4],
    fence_submitted: [bool; 4],
    cursor: usize,
    queue_submit: PfnVkQueueSubmit,
    get_semaphore_fd: PfnVkGetSemaphoreFdKHR,
    destroy_semaphore: PfnVkDestroySemaphore,
    destroy_fence: Option<PfnVkDestroyFence>,
    reset_fences: Option<PfnVkResetFences>,
    wait_for_fences: Option<PfnVkWaitForFences>,
}

// SAFETY: `VkDevice`、`VkQueue`、`VkSemaphore` 与 `VkFence` 在 OpenXR 会话生命周期内由宿主应用保活，
// `VkQueue` 提交由进程级 `queue_lock` 串行化，析构仅在 `VkDevice` 上等待私有 `VkFence`。
unsafe impl Send for SessionVulkanSync {}
unsafe impl Sync for SessionVulkanSync {}

impl SessionVulkanSync {
    /// 当会话绑定了真实 Vulkan 设备且驱动暴露 `vkGetDeviceQueue` / `vkQueueSubmit` / `vkGetSemaphoreFdKHR` 时，
    /// 创建 4 组支持 `VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT` 导出的二值信号量与配套 `VkFence` 轮转使用。
    ///
    /// 无头或未实现上述导出函数的模拟环境优雅返回 `None`。
    ///
    /// # Safety
    /// `ctx` 必须包含有效的宿主 Vulkan 句柄与 `gipa`。
    pub unsafe fn try_init(ctx: &SessionVulkanContext) -> Option<Self> {
        let gipa = ctx.gipa?;
        let gdpa_raw = unsafe { gipa(ctx.instance, c"vkGetDeviceProcAddr".as_ptr()) }?;
        let gdpa: PfnVkGetDeviceProcAddr = unsafe { transmute(gdpa_raw) };

        let get_queue_raw = unsafe { gdpa(ctx.device, c"vkGetDeviceQueue".as_ptr()) }?;
        let create_sem_raw = unsafe { gdpa(ctx.device, c"vkCreateSemaphore".as_ptr()) }?;
        let destroy_sem_raw = unsafe { gdpa(ctx.device, c"vkDestroySemaphore".as_ptr()) }?;
        let queue_submit_raw = unsafe { gdpa(ctx.device, c"vkQueueSubmit".as_ptr()) }?;
        let get_sem_fd_raw = unsafe { gdpa(ctx.device, c"vkGetSemaphoreFdKHR".as_ptr()) }?;

        let create_fence_raw = unsafe { gdpa(ctx.device, c"vkCreateFence".as_ptr()) };
        let destroy_fence_raw = unsafe { gdpa(ctx.device, c"vkDestroyFence".as_ptr()) };
        let reset_fences_raw = unsafe { gdpa(ctx.device, c"vkResetFences".as_ptr()) };
        let wait_fences_raw = unsafe { gdpa(ctx.device, c"vkWaitForFences".as_ptr()) };

        let get_device_queue: PfnVkGetDeviceQueue = unsafe { transmute(get_queue_raw) };
        let create_semaphore: PfnVkCreateSemaphore = unsafe { transmute(create_sem_raw) };
        let destroy_semaphore: PfnVkDestroySemaphore = unsafe { transmute(destroy_sem_raw) };
        let queue_submit: PfnVkQueueSubmit = unsafe { transmute(queue_submit_raw) };
        let get_semaphore_fd: PfnVkGetSemaphoreFdKHR = unsafe { transmute(get_sem_fd_raw) };

        let create_fence: Option<PfnVkCreateFence> =
            create_fence_raw.map(|f| unsafe { transmute(f) });
        let destroy_fence: Option<PfnVkDestroyFence> =
            destroy_fence_raw.map(|f| unsafe { transmute(f) });
        let reset_fences: Option<PfnVkResetFences> =
            reset_fences_raw.map(|f| unsafe { transmute(f) });
        let wait_for_fences: Option<PfnVkWaitForFences> =
            wait_fences_raw.map(|f| unsafe { transmute(f) });

        let mut queue: VkQueue = ptr::null();
        unsafe {
            get_device_queue(
                ctx.device,
                ctx.queue_family_index,
                ctx.queue_index,
                &raw mut queue,
            );
        }
        if queue.is_null() {
            return None;
        }

        let export_info = VkExportSemaphoreCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO,
            p_next: ptr::null(),
            handle_types: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT_KHR,
        };
        let sem_ci = VkSemaphoreCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
            p_next: (&raw const export_info).cast::<c_void>(),
            flags: 0,
        };

        let mut semaphores = [0u64; 4];
        for (idx, slot) in semaphores.iter_mut().enumerate() {
            let mut sem: VkSemaphore = 0;
            let rc = unsafe {
                create_semaphore(ctx.device, &raw const sem_ci, ptr::null(), &raw mut sem)
            };
            if rc != VK_SUCCESS || sem == 0 {
                for &prev in semaphores.iter().take(idx) {
                    if prev != 0 {
                        unsafe { destroy_semaphore(ctx.device, prev, ptr::null()) };
                    }
                }
                return None;
            }
            *slot = sem;
        }

        let mut fences = [0u64; 4];
        if let (Some(cf), Some(df), Some(_), Some(_)) =
            (create_fence, destroy_fence, reset_fences, wait_for_fences)
        {
            let fence_ci = VkFenceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
            };
            for (idx, f_slot) in fences.iter_mut().enumerate() {
                let mut f: VkFence = 0;
                let rc = unsafe { cf(ctx.device, &raw const fence_ci, ptr::null(), &raw mut f) };
                if rc != VK_SUCCESS || f == 0 {
                    for &prev_f in fences.iter().take(idx) {
                        if prev_f != 0 {
                            unsafe { df(ctx.device, prev_f, ptr::null()) };
                        }
                    }
                    fences = [0u64; 4];
                    break;
                }
                *f_slot = f;
            }
        }

        Some(Self {
            device: ctx.device,
            queue,
            queue_lock: vk_queue_mutex(queue),
            semaphores,
            fences,
            fence_submitted: [false; 4],
            cursor: 0,
            queue_submit,
            get_semaphore_fd,
            destroy_semaphore,
            destroy_fence,
            reset_fences,
            wait_for_fences,
        })
    }

    /// 在宿主绑定的 `VkQueue` 上异步提交二值信号量并立即导出 `SYNC_FD`（绝不调用 `vkQueueWaitIdle` / `vkDeviceWaitIdle`）。
    ///
    /// 按 Vulkan 规范：当队列工作已完成时 `vkGetSemaphoreFdKHR` 可能返回 `-1`（视为已就绪，无需附带 FD）。
    pub fn export_end_frame_sync_fd(&mut self) -> Result<Option<OwnedFd>, XrResult> {
        let idx = self.cursor;
        self.cursor = (self.cursor + 1) % self.semaphores.len();
        let sem = self.semaphores[idx];
        let fence = self.fences[idx];

        // 复用 4 帧前的槽位前，在 `VkDevice` 上确认前次提交批次已退休并复位私有栅栏（零 `VkQueue` 访问）。
        if fence != 0
            && self.fence_submitted[idx]
            && let (Some(wait_fn), Some(reset_fn)) = (self.wait_for_fences, self.reset_fences)
        {
            let wait_rc = unsafe {
                wait_fn(
                    self.device,
                    1,
                    &raw const fence,
                    1,
                    SYNC_FENCE_WAIT_TIMEOUT_NS,
                )
            };
            if wait_rc != VK_SUCCESS {
                return Err(XrResult::ERROR_RUNTIME_FAILURE);
            }
            let reset_rc = unsafe { reset_fn(self.device, 1, &raw const fence) };
            if reset_rc != VK_SUCCESS {
                return Err(XrResult::ERROR_RUNTIME_FAILURE);
            }
            self.fence_submitted[idx] = false;
        }

        let submit_info = VkSubmitInfo {
            s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
            p_next: ptr::null(),
            wait_semaphore_count: 0,
            p_wait_semaphores: ptr::null(),
            p_wait_dst_stage_mask: ptr::null(),
            command_buffer_count: 0,
            p_command_buffers: ptr::null(),
            signal_semaphore_count: 1,
            p_signal_semaphores: &raw const sem,
        };

        let submit_rc = {
            let _q_guard = self.queue_lock.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: 仅在 `xrEndFrame` 允许窗口内按进程级 `VkQueue` 锁串行异步插入 signal semaphore + fence。
            unsafe { (self.queue_submit)(self.queue, 1, &raw const submit_info, fence) }
        };
        if submit_rc != VK_SUCCESS {
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }
        if fence != 0 {
            self.fence_submitted[idx] = true;
        }

        let get_fd_info = VkSemaphoreGetFdInfoKHR {
            s_type: VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR,
            p_next: ptr::null(),
            semaphore: sem,
            handle_type: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT_KHR,
        };
        let mut raw_fd: c_int = -1;
        // SAFETY: 按 Vulkan SYNC_FD copy transference 语义立即导出独立内核 sync_file FD 并复位信号量状态。
        let fd_rc = unsafe {
            (self.get_semaphore_fd)(self.device, &raw const get_fd_info, &raw mut raw_fd)
        };
        if fd_rc != VK_SUCCESS {
            return Err(XrResult::ERROR_RUNTIME_FAILURE);
        }

        if raw_fd >= 0 {
            // SAFETY: `raw_fd >= 0` 刚由 Vulkan 驱动成功导出，所有权归本函数返回并由调用方托管关闭。
            Ok(Some(unsafe {
                std::os::unix::io::FromRawFd::from_raw_fd(raw_fd)
            }))
        } else {
            Ok(None)
        }
    }
}

impl Drop for SessionVulkanSync {
    fn drop(&mut self) {
        let mut pending_fences = [0u64; 4];
        let mut pending_count = 0usize;
        for (i, &f) in self.fences.iter().enumerate() {
            if f != 0 && self.fence_submitted[i] {
                pending_fences[pending_count] = f;
                pending_count += 1;
            }
        }
        if pending_count > 0
            && let Some(wait_fn) = self.wait_for_fences
        {
            // SAFETY: 仅在 `VkDevice` 上等待本会话已提交的私有 `VkFence`，绝不在 `xrDestroySession`/`xrDestroyInstance`
            // 期间调用 `vkQueueWaitIdle` 触碰宿主仍在并发使用的 `VkQueue`。
            unsafe {
                let _ = wait_fn(
                    self.device,
                    pending_count as u32,
                    pending_fences.as_ptr(),
                    1,
                    SYNC_FENCE_WAIT_TIMEOUT_NS,
                );
            }
        }
        for &sem in &self.semaphores {
            if sem != 0 {
                // SAFETY: 本会话全部引用批次已通过私有栅栏确认完成，安全释放二值导出信号量。
                unsafe { (self.destroy_semaphore)(self.device, sem, ptr::null()) };
            }
        }
        if let Some(df) = self.destroy_fence {
            for &f in &self.fences {
                if f != 0 {
                    // SAFETY: 所有已提交栅栏已等待完成，安全释放栅栏。
                    unsafe { df(self.device, f, ptr::null()) };
                }
            }
        }
    }
}
