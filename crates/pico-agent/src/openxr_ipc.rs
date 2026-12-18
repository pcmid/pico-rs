use std::collections::HashMap;
use std::ffi::CString;
use std::net::Shutdown;
use std::os::unix::io::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pico_ipc::IpcError;
use pico_ipc::render::{
    ImportedGpuImageDesc, ProjectionLayerDesc, RenderOkEnvelope, RenderRequestEnvelope,
    RenderRpcError, RenderWireResponse, SwapchainBacking, recv_render_request,
    send_render_response,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::time::MonotonicNs;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::gpu_vulkan::VulkanSwapchainImages;

/// 服务端 Swapchain 分配模式：
/// - `MetadataOnly`：M1 纯元数据槽位模式（不附带 GPU FD）；
/// - `HeadlessGpuFd`：无头 Vulkan / 外部内存 FD 模式（服务端单向分配每个槽位的独立 `memfd` 图像句柄与可选同步信号量 FD，经 `SCM_RIGHTS` 下发给客户端导入）；
/// - `VulkanOrHeadless`：M2 生产模式——按客户端 `vulkan_device_uuid` 匹配跨厂商物理 GPU 分配真实 DMA-BUF / Opaque FD 3 槽 Swapchain；全零 UUID 无头测试环境安全保持纯元数据兜底。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapchainAllocMode {
    MetadataOnly {
        slot_count: u32,
    },
    HeadlessGpuFd {
        slot_count: u32,
        has_sync_semaphore: bool,
    },
    VulkanOrHeadless {
        slot_count: u32,
    },
}

/// 经 `EndFrameRequest` 锁定并递交给下游 GPU 预处理/硬件编码管线的单帧提交描述。
pub struct SubmittedOpenXrFrame {
    pub session_id: u64,
    pub display_time: MonotonicNs,
    pub layers: Vec<ProjectionLayerDesc>,
    pub in_flight_slots: Vec<(u64, u32)>,
    pub vulkan_slots: Vec<(u64, u32, Arc<VulkanSwapchainImages>)>,
    pub sync_fd: Option<OwnedFd>,
}

impl Default for SwapchainAllocMode {
    fn default() -> Self {
        Self::MetadataOnly { slot_count: 3 }
    }
}

/// 下游帧消费模式：
/// - `Immediate`：立即完成消费（`EndFrame` 同步归还 `InFlightConsumer -> Free`）；
/// - `Deferred`：延迟消费（保留在 `InFlightConsumer`，由外部管线或集成测试显式调用 `CompleteOpenXrConsume` 归还）；
/// - `DeferredAutoDrain`：生产默认异步延迟消费；若已挂载外部 `openxr_frame_tx` 则移交外部预处理/编码管线归还，
///   若尚未挂载外部编码管线则由运行时内置异步排空任务等待内核 `sync_fd` 可读就绪后再归还 `Free`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameConsumeMode {
    #[default]
    Immediate,
    Deferred,
    DeferredAutoDrain,
}

#[derive(Debug)]
pub struct AllocatedSwapchainBacking {
    pub backing: SwapchainBacking,
    /// 服务端持有的图像与同步信号量句柄：销毁 Swapchain / Session 或客户端断开时自动 Drop 关闭，零 FD 泄漏。
    pub server_fds: Vec<OwnedFd>,
}

/// 服务端单向分配 Swapchain 后备存储（严格禁止客户端本地自建导出图像）。
pub fn allocate_swapchain_backing(
    mode: SwapchainAllocMode,
    width: u32,
    height: u32,
    format: u32,
    array_size: u32,
) -> Result<AllocatedSwapchainBacking, RenderRpcError> {
    if width == 0 || height == 0 || array_size == 0 {
        return Err(RenderRpcError::ProtocolViolation {
            detail: format!(
                "invalid swapchain parameters: width={width}, height={height}, array_size={array_size}"
            ),
        });
    }
    match mode {
        SwapchainAllocMode::MetadataOnly { slot_count }
        | SwapchainAllocMode::VulkanOrHeadless { slot_count } => {
            if slot_count == 0 {
                return Err(RenderRpcError::ProtocolViolation {
                    detail: "swapchain slot_count must not be 0".to_owned(),
                });
            }
            Ok(AllocatedSwapchainBacking {
                backing: SwapchainBacking::MetadataOnly { slot_count },
                server_fds: Vec::new(),
            })
        }
        SwapchainAllocMode::HeadlessGpuFd {
            slot_count,
            has_sync_semaphore,
        } => {
            if slot_count == 0 {
                return Err(RenderRpcError::ProtocolViolation {
                    detail: "swapchain slot_count must not be 0".to_owned(),
                });
            }
            // 按 4 字节/像素最小页面对齐计算单槽位内存大小（无头模式下为标准外部内存导出尺寸上限防 OOM 封顶至 4MiB）
            let row_pitch = width.saturating_mul(4);
            let raw_bytes = u64::from(row_pitch)
                .saturating_mul(u64::from(height))
                .saturating_mul(u64::from(array_size));
            let alloc_bytes = raw_bytes.clamp(4096, 4 * 1024 * 1024);

            let mut images = Vec::with_capacity(slot_count as usize);
            let mut server_fds =
                Vec::with_capacity(slot_count as usize + usize::from(has_sync_semaphore));

            for idx in 0..slot_count {
                let fd = create_headless_backing_memfd(
                    &format!("pico-swapchain-img-{idx}"),
                    alloc_bytes,
                )
                .map_err(|err| RenderRpcError::Internal {
                    detail: format!("server failed to allocate swapchain image FD: {err}"),
                })?;
                server_fds.push(fd);
                images.push(ImportedGpuImageDesc {
                    width,
                    height,
                    format,
                    memory_size: alloc_bytes,
                    row_pitch,
                    drm_format_modifier: Some(0),
                });
            }

            if has_sync_semaphore {
                let sem_fd = create_headless_backing_memfd("pico-swapchain-sync-sem", 4096)
                    .map_err(|err| RenderRpcError::Internal {
                        detail: format!(
                            "server failed to allocate swapchain sync semaphore FD: {err}"
                        ),
                    })?;
                server_fds.push(sem_fd);
            }

            Ok(AllocatedSwapchainBacking {
                backing: SwapchainBacking::ImportedGpuImages {
                    images,
                    has_sync_semaphore,
                },
                server_fds,
            })
        }
    }
}

fn create_headless_backing_memfd(name: &str, size_bytes: u64) -> Result<OwnedFd, std::io::Error> {
    let c_name = CString::new(name).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "memfd name contains NUL")
    })?;
    // SAFETY: 合法 NUL 结尾名称，带 MFD_CLOEXEC。
    let raw_fd = unsafe { libc::memfd_create(c_name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw_fd >= 0` 刚由内核创建并独占。
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: 调整 memfd 尺寸为指定字节数。
    if unsafe { libc::ftruncate(fd.as_raw_fd(), size_bytes as libc::off_t) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(fd)
}

/// 复制服务端持有的 FD 集合以经 `SCM_RIGHTS` 安全发送给客户端（发送完毕即自动关闭副本，不转移服务端句柄所有权）。
pub fn dup_fds_cloexec(fds: &[OwnedFd]) -> Result<Vec<OwnedFd>, std::io::Error> {
    let mut out = Vec::with_capacity(fds.len());
    for fd in fds {
        // SAFETY: `F_DUPFD_CLOEXEC` 对有效 FD 复制一个带 CLOEXEC 的独立描述符。
        let dup_raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `dup_raw >= 0` 刚由 `fcntl` 返回。
        out.push(unsafe { OwnedFd::from_raw_fd(dup_raw) });
    }
    Ok(out)
}

/// `openxr.sock` 服务端发往 `DaemonCore` 的单任务请求事件。
pub enum RenderServerEvent {
    Request {
        client_id: u64,
        request: RenderRequestEnvelope,
        received_fds: Vec<OwnedFd>,
        reply: oneshot::Sender<(RenderWireResponse, Vec<OwnedFd>)>,
    },
    ClientDisconnected {
        client_id: u64,
    },
}

#[derive(Default)]
struct ActiveRenderClients {
    shutting_down: bool,
    streams: HashMap<u64, StdUnixStream>,
}

impl ActiveRenderClients {
    fn shutdown_all(&mut self) {
        self.shutting_down = true;
        for (_, stream) in self.streams.drain() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

struct ActiveClientsShutdownGuard(Arc<Mutex<ActiveRenderClients>>);

impl Drop for ActiveClientsShutdownGuard {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown_all();
    }
}

struct AbortListenersGuard(Vec<JoinHandle<()>>);

impl Drop for AbortListenersGuard {
    fn drop(&mut self) {
        for h in self.0.drain(..) {
            h.abort();
        }
    }
}

fn bind_openxr_listener(socket_path: &Path) -> Result<tokio::net::UnixListener, IpcError> {
    RuntimePaths::remove_stale_socket(socket_path)?;
    let listener = StdUnixListener::bind(socket_path)?;
    let _ = std::fs::set_permissions(
        socket_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    );
    listener.set_nonblocking(true)?;
    Ok(tokio::net::UnixListener::from_std(listener)?)
}

/// 启动单路径 `openxr.sock` Render `v2.0` 服务端。
///
/// 使用 `pico_ipc::render::{recv_render_request, send_render_response}` 原生同步 `SCM_RIGHTS` 收发，
/// 确保与 `pico-openxr` 的 `RenderIpcClient` 字节级兼容且全异常路径零 FD 泄漏；
/// 停服或任务取消（`abort`）时自动对全部在途客户端流执行 `shutdown(Shutdown::Both)`，
/// 立即唤醒 `spawn_blocking` 内的阻塞 `recvmsg` 并退出，防止卡死 `Runtime` 退出及 `agent.lock` 释放。
pub fn spawn_openxr_ipc_server(
    socket_path: &Path,
    core_tx: mpsc::Sender<RenderServerEvent>,
) -> Result<(JoinHandle<()>, tokio::sync::oneshot::Sender<()>), IpcError> {
    spawn_openxr_ipc_servers(&[socket_path.to_path_buf()], core_tx)
}

/// 启动多路径等效 `openxr.sock` Render `v2.0` 服务端（如主运行目录 + `$XDG_STATE_HOME/pico-rs/openxr.sock` 容器直通回退）。
///
/// 全部监听套接字共享同一全局递增 `client_id` 分配器、同一 `ActiveRenderClients` 停服表与同一 `core_tx`，
/// 杜绝跨套接字 `raw_client_id` 碰撞并确保停服/取消时同步中断全部在途阻塞读取。
pub fn spawn_openxr_ipc_servers(
    socket_paths: &[PathBuf],
    core_tx: mpsc::Sender<RenderServerEvent>,
) -> Result<(JoinHandle<()>, tokio::sync::oneshot::Sender<()>), IpcError> {
    let mut unique_paths: Vec<PathBuf> = Vec::with_capacity(socket_paths.len());
    for path in socket_paths {
        if !unique_paths.iter().any(|existing| existing == path) {
            unique_paths.push(path.clone());
        }
    }
    if unique_paths.is_empty() {
        return Err(IpcError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "at least one openxr.sock path is required",
        )));
    }

    let mut bound_paths: Vec<PathBuf> = Vec::with_capacity(unique_paths.len());
    let mut tokio_listeners: Vec<(PathBuf, tokio::net::UnixListener)> =
        Vec::with_capacity(unique_paths.len());
    for path in unique_paths {
        match bind_openxr_listener(&path) {
            Ok(listener) => {
                bound_paths.push(path.clone());
                tokio_listeners.push((path, listener));
            }
            Err(err) => {
                for created in &bound_paths {
                    let _ = RuntimePaths::remove_stale_socket(created);
                }
                return Err(err);
            }
        }
    }

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let (accept_stop_tx, accept_stop_rx) = tokio::sync::watch::channel(false);
    let next_client_id = Arc::new(AtomicU64::new(1));
    let active_clients = Arc::new(Mutex::new(ActiveRenderClients::default()));

    let handle = tokio::spawn(async move {
        let _shutdown_guard = ActiveClientsShutdownGuard(Arc::clone(&active_clients));
        let mut accept_handles = Vec::with_capacity(tokio_listeners.len());

        for (sock_path, tokio_listener) in tokio_listeners {
            let mut stop_rx = accept_stop_rx.clone();
            let next_id = Arc::clone(&next_client_id);
            let clients = Arc::clone(&active_clients);
            let tx = core_tx.clone();
            let accept_handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        accept_res = tokio_listener.accept() => {
                            match accept_res {
                                Ok((tokio_stream, _)) => {
                                    let Ok(std_stream) = tokio_stream.into_std() else {
                                        continue;
                                    };
                                    let _ = std_stream.set_nonblocking(false);
                                    let Ok(control_clone) = std_stream.try_clone() else {
                                        let _ = std_stream.shutdown(Shutdown::Both);
                                        continue;
                                    };
                                    let client_id = next_id.fetch_add(1, Ordering::Relaxed);
                                    {
                                        let mut guard =
                                            clients.lock().unwrap_or_else(|e| e.into_inner());
                                        if guard.shutting_down {
                                            let _ = std_stream.shutdown(Shutdown::Both);
                                            continue;
                                        }
                                        guard.streams.insert(client_id, control_clone);
                                    }
                                    let client_tx = tx.clone();
                                    let clients_for_worker = Arc::clone(&clients);
                                    tokio::task::spawn_blocking(move || {
                                        serve_render_client_blocking(client_id, std_stream, client_tx);
                                        clients_for_worker
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .streams
                                            .remove(&client_id);
                                    });
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        path = %sock_path.display(),
                                        ?err,
                                        "openxr.sock accept failed"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                }
            });
            accept_handles.push(accept_handle);
        }

        let mut listeners_guard = AbortListenersGuard(accept_handles);
        let _ = shutdown_rx.await;
        let _ = accept_stop_tx.send(true);
        active_clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown_all();
        for h in listeners_guard.0.drain(..) {
            h.abort();
            let _ = h.await;
        }
    });

    Ok((handle, shutdown_tx))
}

fn serve_render_client_blocking(
    client_id: u64,
    stream: StdUnixStream,
    core_tx: mpsc::Sender<RenderServerEvent>,
) {
    loop {
        let (request, received_fds) = match recv_render_request(&stream) {
            Ok(pair) => pair,
            Err(IpcError::UnexpectedEof) => break,
            Err(err) => {
                tracing::debug!(client_id, ?err, "openxr.sock client read loop ended");
                break;
            }
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        if core_tx
            .blocking_send(RenderServerEvent::Request {
                client_id,
                request,
                received_fds,
                reply: reply_tx,
            })
            .is_err()
        {
            break;
        }

        let (wire_resp, out_fds) = match reply_rx.blocking_recv() {
            Ok(pair) => pair,
            Err(_) => (
                Err(RenderRpcError::Internal {
                    detail: "pico-agent core event loop has stopped".to_owned(),
                }),
                Vec::new(),
            ),
        };

        let borrowed: Vec<BorrowedFd<'_>> = out_fds.iter().map(AsFd::as_fd).collect();
        if let Err(err) = send_render_response(&stream, &wire_resp, &borrowed) {
            tracing::debug!(client_id, ?err, "openxr.sock failed to send response");
            // `out_fds` 在此随作用域自动 Drop 关闭，零 FD 泄漏
            break;
        }
        // `out_fds` 副本在发送给内核后立即自动 Drop 关闭
    }

    let _ = core_tx.blocking_send(RenderServerEvent::ClientDisconnected { client_id });
}

/// 便捷校验帮助函数：构造 `RenderOkEnvelope` 成功响应。
pub const fn ok_resp(payload: RenderOkEnvelope) -> RenderWireResponse {
    Ok(payload)
}
