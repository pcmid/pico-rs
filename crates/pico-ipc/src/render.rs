use std::collections::VecDeque;
use std::net::Shutdown;
use std::os::unix::io::{BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::IpcError;
use crate::scm_rights::{recv_json_with_fds, send_json_with_fds};
use crate::time::MonotonicNs;
use crate::version::IpcVersion;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum RenderRpcError {
    #[error("protocol version mismatch: {detail}")]
    VersionMismatch { detail: String },

    #[error("invalid OpenXR session ID: {session_id}")]
    InvalidSession { session_id: u64 },

    #[error("invalid swapchain ID: {swapchain_id}")]
    InvalidSwapchain { swapchain_id: u64 },

    #[error("invalid swapchain slot state transition: {detail}")]
    InvalidSlotTransition { detail: String },

    #[error("invalid render protocol call order or argument: {detail}")]
    ProtocolViolation { detail: String },

    #[error("server internal error: {detail}")]
    Internal { detail: String },
}

#[derive(Debug, thiserror::Error)]
pub enum RenderClientError {
    #[error("transport error: {0}")]
    Transport(#[from] IpcError),

    #[error("server returned error: {0}")]
    Server(#[from] RenderRpcError),

    #[error("response variant mismatch: expected {expected}, got {actual}")]
    UnexpectedResponseVariant {
        expected: &'static str,
        actual: &'static str,
    },

    #[error("server omitted required file descriptor: {0}")]
    MissingExpectedFd(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedGpuImageDesc {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub memory_size: u64,
    pub row_pitch: u32,
    pub drm_format_modifier: Option<u64>,
}

/// 服务端单向分配的 Swapchain 后备存储描述。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SwapchainBacking {
    MetadataOnly {
        slot_count: u32,
    },
    ImportedGpuImages {
        images: Vec<ImportedGpuImageDesc>,
        has_sync_semaphore: bool,
    },
}

impl SwapchainBacking {
    pub fn slot_count(&self) -> u32 {
        match self {
            Self::MetadataOnly { slot_count } => *slot_count,
            Self::ImportedGpuImages { images, .. } => images.len() as u32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EyeFovDesc {
    pub angle_left: f32,
    pub angle_right: f32,
    pub angle_up: f32,
    pub angle_down: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapchainSubImageRect {
    pub swapchain_id: u64,
    pub array_index: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectionViewDesc {
    pub sub_image: SwapchainSubImageRect,
    pub orientation_xyzw: [f32; 4],
    pub position_xyz: [f32; 3],
    pub fov_radians: [f32; 4],
}

/// 渲染该投影层时对应的 `PICOTRK2` 头显追踪世界系头部位姿与原始头显单调时钟纳秒时间戳。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderHeadPoseDesc {
    pub orientation_xyzw: [f32; 4],
    pub position_xyz: [f32; 3],
    #[serde(default)]
    pub hmd_timestamp_ns: u64,
    #[serde(default)]
    pub host_sample_time_ns: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectionLayerDesc {
    pub views: Vec<ProjectionViewDesc>,
    #[serde(default)]
    pub render_head_pose: Option<RenderHeadPoseDesc>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameSyncDesc {
    pub timeline_semaphore_value: Option<u64>,
    pub has_acquire_fence_fd: bool,
}

// =============================================================================
// Render v2.0 请求与对应成功载荷
// =============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderHandshakeRequest {
    pub client_version: IpcVersion,
    pub application_name: String,
    /// 同进程 `XrInstance` 并发渲染连接池附加握手令牌：携带主连接获发的 16 字节能力令牌以共享同一服务端 `client_id`。
    #[serde(default)]
    pub attach_client_token: Option<[u8; 16]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderHandshakeOk {
    pub negotiated_version: IpcVersion,
    pub runtime_name: String,
    /// 服务端颁发给主连接的实例级多连接附加令牌；旧版或单连接模拟服务端可省略（`None`）。
    #[serde(default)]
    pub client_token: Option<[u8; 16]>,
    /// 服务端按当前 VR 清晰度档位推荐的单眼渲染宽度（为 `0` 时客户端回退 `DEFAULT_EYE_WIDTH`）。
    #[serde(default)]
    pub recommended_eye_width: u32,
    /// 服务端按当前 VR 清晰度档位推荐的单眼渲染高度（为 `0` 时客户端回退 `DEFAULT_EYE_HEIGHT`）。
    #[serde(default)]
    pub recommended_eye_height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub vulkan_device_uuid: [u8; 16],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionOk {
    pub session_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroySessionRequest {
    pub session_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroySessionOk;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndSessionRequest {
    pub session_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndSessionOk;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSwapchainRequest {
    pub session_id: u64,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub array_size: u32,
    pub sample_count: u32,
    pub usage_flags: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSwapchainOk {
    pub swapchain_id: u64,
    pub backing: SwapchainBacking,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroySwapchainRequest {
    pub session_id: u64,
    pub swapchain_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroySwapchainOk;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquireSwapchainImageRequest {
    pub session_id: u64,
    pub swapchain_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquireSwapchainImageOk {
    pub slot_index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitSwapchainImageRequest {
    pub session_id: u64,
    pub swapchain_id: u64,
    pub timeout_ns: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitSwapchainImageOk {
    pub slot_index: u32,
    #[serde(default)]
    pub timed_out: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSwapchainImageRequest {
    pub session_id: u64,
    pub swapchain_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSwapchainImageOk {
    pub released_slot_index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitFrameRequest {
    pub session_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitFrameOk {
    pub predicted_display_time: MonotonicNs,
    pub predicted_display_period_ns: i64,
    pub should_render: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginFrameRequest {
    pub session_id: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginFrameOk {
    /// 上一帧尚未 `EndFrame` 即再次 `BeginFrame` 时为 `true`，对应 `XR_FRAME_DISCARDED`。
    #[serde(default)]
    pub frame_discarded: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EndFrameRequest {
    pub session_id: u64,
    pub display_time: MonotonicNs,
    pub layers: Vec<ProjectionLayerDesc>,
    pub sync: FrameSyncDesc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndFrameOk {
    pub in_flight_slots: Vec<(u64, u32)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RenderRequestEnvelope {
    Handshake(RenderHandshakeRequest),
    CreateSession(CreateSessionRequest),
    EndSession(EndSessionRequest),
    DestroySession(DestroySessionRequest),
    CreateSwapchain(CreateSwapchainRequest),
    DestroySwapchain(DestroySwapchainRequest),
    AcquireSwapchainImage(AcquireSwapchainImageRequest),
    WaitSwapchainImage(WaitSwapchainImageRequest),
    ReleaseSwapchainImage(ReleaseSwapchainImageRequest),
    WaitFrame(WaitFrameRequest),
    BeginFrame(BeginFrameRequest),
    EndFrame(EndFrameRequest),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenderOkEnvelope {
    Handshake(RenderHandshakeOk),
    CreateSession(CreateSessionOk),
    EndSession(EndSessionOk),
    DestroySession(DestroySessionOk),
    CreateSwapchain(CreateSwapchainOk),
    DestroySwapchain(DestroySwapchainOk),
    AcquireSwapchainImage(AcquireSwapchainImageOk),
    WaitSwapchainImage(WaitSwapchainImageOk),
    ReleaseSwapchainImage(ReleaseSwapchainImageOk),
    WaitFrame(WaitFrameOk),
    BeginFrame(BeginFrameOk),
    EndFrame(EndFrameOk),
}

impl RenderOkEnvelope {
    pub const fn variant_name(&self) -> &'static str {
        match self {
            Self::Handshake(_) => "Handshake",
            Self::CreateSession(_) => "CreateSession",
            Self::EndSession(_) => "EndSession",
            Self::DestroySession(_) => "DestroySession",
            Self::CreateSwapchain(_) => "CreateSwapchain",
            Self::DestroySwapchain(_) => "DestroySwapchain",
            Self::AcquireSwapchainImage(_) => "AcquireSwapchainImage",
            Self::WaitSwapchainImage(_) => "WaitSwapchainImage",
            Self::ReleaseSwapchainImage(_) => "ReleaseSwapchainImage",
            Self::WaitFrame(_) => "WaitFrame",
            Self::BeginFrame(_) => "BeginFrame",
            Self::EndFrame(_) => "EndFrame",
        }
    }
}

pub type RenderWireResponse = Result<RenderOkEnvelope, RenderRpcError>;

/// 强类型渲染 RPC 特征：每个请求类型绑定唯一 `OkPayload`，从编译期封死忽略服务端错误的可能。
pub trait RenderRpc {
    type OkPayload: Serialize + DeserializeOwned;
    const EXPECTED_VARIANT: &'static str;

    fn to_request_envelope(&self) -> RenderRequestEnvelope;
    fn extract_ok(ok: RenderOkEnvelope) -> Result<Self::OkPayload, RenderClientError>;
}

macro_rules! impl_render_rpc {
    ($req_ty:ty, $ok_ty:ty, $variant:ident) => {
        impl RenderRpc for $req_ty {
            type OkPayload = $ok_ty;
            const EXPECTED_VARIANT: &'static str = stringify!($variant);

            fn to_request_envelope(&self) -> RenderRequestEnvelope {
                RenderRequestEnvelope::$variant(self.clone())
            }

            fn extract_ok(ok: RenderOkEnvelope) -> Result<Self::OkPayload, RenderClientError> {
                match ok {
                    RenderOkEnvelope::$variant(payload) => Ok(payload),
                    other => Err(RenderClientError::UnexpectedResponseVariant {
                        expected: Self::EXPECTED_VARIANT,
                        actual: other.variant_name(),
                    }),
                }
            }
        }
    };
}

impl_render_rpc!(RenderHandshakeRequest, RenderHandshakeOk, Handshake);
impl_render_rpc!(CreateSessionRequest, CreateSessionOk, CreateSession);
impl_render_rpc!(EndSessionRequest, EndSessionOk, EndSession);
impl_render_rpc!(DestroySessionRequest, DestroySessionOk, DestroySession);
impl_render_rpc!(CreateSwapchainRequest, CreateSwapchainOk, CreateSwapchain);
impl_render_rpc!(
    DestroySwapchainRequest,
    DestroySwapchainOk,
    DestroySwapchain
);
impl_render_rpc!(
    AcquireSwapchainImageRequest,
    AcquireSwapchainImageOk,
    AcquireSwapchainImage
);
impl_render_rpc!(
    WaitSwapchainImageRequest,
    WaitSwapchainImageOk,
    WaitSwapchainImage
);
impl_render_rpc!(
    ReleaseSwapchainImageRequest,
    ReleaseSwapchainImageOk,
    ReleaseSwapchainImage
);
impl_render_rpc!(WaitFrameRequest, WaitFrameOk, WaitFrame);
impl_render_rpc!(BeginFrameRequest, BeginFrameOk, BeginFrame);
impl_render_rpc!(EndFrameRequest, EndFrameOk, EndFrame);

pub struct RenderIpcClient {
    stream: UnixStream,
}

impl RenderIpcClient {
    pub fn new(stream: UnixStream) -> Self {
        Self { stream }
    }

    pub fn into_inner(self) -> UnixStream {
        self.stream
    }

    pub fn call<R: RenderRpc>(
        &mut self,
        req: &R,
        fds: &[BorrowedFd<'_>],
    ) -> Result<(R::OkPayload, Vec<OwnedFd>), RenderClientError> {
        let envelope = req.to_request_envelope();
        if let Err(err) = send_json_with_fds(&self.stream, &envelope, fds) {
            let _ = self.stream.shutdown(Shutdown::Both);
            return Err(RenderClientError::Transport(err));
        }
        let (wire_resp, recv_fds): (RenderWireResponse, Vec<OwnedFd>) =
            match recv_json_with_fds(&self.stream) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = self.stream.shutdown(Shutdown::Both);
                    return Err(RenderClientError::Transport(err));
                }
            };
        let ok_envelope = wire_resp.map_err(RenderClientError::Server)?;
        match R::extract_ok(ok_envelope) {
            Ok(payload) => Ok((payload, recv_fds)),
            Err(err) => {
                let _ = self.stream.shutdown(Shutdown::Both);
                Err(err)
            }
        }
    }

    pub fn call_with_read_timeout<R: RenderRpc>(
        &mut self,
        req: &R,
        fds: &[BorrowedFd<'_>],
        read_timeout: Option<Duration>,
    ) -> Result<(R::OkPayload, Vec<OwnedFd>), RenderClientError> {
        let prev_timeout = self.stream.read_timeout().ok().flatten();
        self.stream
            .set_read_timeout(read_timeout)
            .map_err(IpcError::Io)?;
        let res = self.call(req, fds);
        let _ = self.stream.set_read_timeout(prev_timeout);
        res
    }
}

pub fn recv_render_request(
    stream: &UnixStream,
) -> Result<(RenderRequestEnvelope, Vec<OwnedFd>), IpcError> {
    recv_json_with_fds(stream)
}

pub fn send_render_response(
    stream: &UnixStream,
    resp: &RenderWireResponse,
    fds: &[BorrowedFd<'_>],
) -> Result<(), IpcError> {
    send_json_with_fds(stream, resp, fds)
}

// =============================================================================
// 服务端统一四态 Swapchain 槽位状态机
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SwapchainSlotState {
    Free,
    AcquiredByApp,
    ReleasedReady,
    InFlightConsumer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitSlotStatus {
    /// 队首已获取槽位已脱离下游消费并完成 `wait`，应用可安全写入。
    Ready(u32),
    /// 队首已获取槽位仍处于 `InFlightConsumer`，需等待 `complete_consume` 归还或超时返回 `XR_TIMEOUT_EXPIRED`。
    PendingConsumer(u32),
}

#[derive(Clone, Debug)]
pub struct SwapchainSlotTracker {
    slots: Vec<SwapchainSlotState>,
    acquired_fifo: VecDeque<u32>,
    in_flight_fifo: VecDeque<u32>,
    front_waited: bool,
    latest_released: Option<u32>,
    next_cursor: usize,
}

impl SwapchainSlotTracker {
    pub fn from_backing(backing: &SwapchainBacking) -> Result<Self, RenderRpcError> {
        Self::new(backing.slot_count())
    }

    pub fn new(slot_count: u32) -> Result<Self, RenderRpcError> {
        if slot_count == 0 {
            return Err(RenderRpcError::ProtocolViolation {
                detail: "swapchain slot count must not be 0".to_owned(),
            });
        }
        Ok(Self {
            slots: vec![SwapchainSlotState::Free; slot_count as usize],
            acquired_fifo: VecDeque::with_capacity(slot_count as usize),
            in_flight_fifo: VecDeque::with_capacity(slot_count as usize),
            front_waited: false,
            latest_released: None,
            next_cursor: 0,
        })
    }

    pub fn slot_count(&self) -> u32 {
        self.slots.len() as u32
    }

    pub fn slot_state(&self, slot_index: u32) -> Option<SwapchainSlotState> {
        self.slots.get(slot_index as usize).copied()
    }

    /// 按 OpenXR 1.0 Section 10.7 规范获取下一个图像槽位索引：
    /// - 仅当全部槽位均已被应用获取且尚未 `ReleaseSwapchainImage` 时返回 `InvalidSlotTransition`（映射为 `XR_ERROR_CALL_ORDER_INVALID`）；
    /// - 优先分配 `Free` 槽位；若无 `Free` 槽位但存在已提交给下游的 `InFlightConsumer` 槽位，则按提交 FIFO 预约最早的在途槽位索引，
    ///   同时保持其 `InFlightConsumer` 状态直至 `WaitSwapchainImage` 等到下游 `complete_consume` 归还；
    /// - 若既无 `Free` 也无未预约的 `InFlightConsumer`，最后回收未被 `EndFrame` 锁定的废弃 `ReleasedReady` 槽位（如单槽位丢帧重取）。
    pub fn acquire(&mut self) -> Result<u32, RenderRpcError> {
        let total = self.slots.len();
        if self.acquired_fifo.len() >= total {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: "all swapchain slots are already acquired and not yet released".to_owned(),
            });
        }

        for offset in 0..total {
            let idx = (self.next_cursor + offset) % total;
            let idx_u32 = idx as u32;
            if self.slots[idx] == SwapchainSlotState::Free && !self.acquired_fifo.contains(&idx_u32)
            {
                self.slots[idx] = SwapchainSlotState::AcquiredByApp;
                self.next_cursor = (idx + 1) % total;
                self.acquired_fifo.push_back(idx_u32);
                return Ok(idx_u32);
            }
        }

        for &idx_u32 in &self.in_flight_fifo {
            if self.slots[idx_u32 as usize] == SwapchainSlotState::InFlightConsumer
                && !self.acquired_fifo.contains(&idx_u32)
            {
                self.next_cursor = (idx_u32 as usize + 1) % total;
                self.acquired_fifo.push_back(idx_u32);
                return Ok(idx_u32);
            }
        }

        if let Some(ready_idx) = self.latest_released
            && self.slots[ready_idx as usize] == SwapchainSlotState::ReleasedReady
            && !self.acquired_fifo.contains(&ready_idx)
        {
            self.latest_released = None;
            self.slots[ready_idx as usize] = SwapchainSlotState::AcquiredByApp;
            self.next_cursor = (ready_idx as usize + 1) % total;
            self.acquired_fifo.push_back(ready_idx);
            return Ok(ready_idx);
        }

        Err(RenderRpcError::InvalidSlotTransition {
            detail: "all swapchain slots are already acquired and not yet released".to_owned(),
        })
    }

    /// 非阻塞检查并尝试推进队首已获取槽位的 `WaitSwapchainImage` 状态：
    /// - 未先 `acquire` 或同一队首重复 `wait` 返回 `InvalidSlotTransition`；
    /// - 队首已是 `AcquiredByApp` 时置 `front_waited = true` 并返回 `Ready(front)`；
    /// - 队首仍在 `InFlightConsumer` 时保持 `front_waited = false` 并返回 `PendingConsumer(front)`。
    pub fn try_wait_acquired(&mut self) -> Result<WaitSlotStatus, RenderRpcError> {
        let Some(&front) = self.acquired_fifo.front() else {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: "AcquireSwapchainImage must be called before WaitSwapchainImage".to_owned(),
            });
        };
        if self.front_waited {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: format!(
                    "front slot {front} has already completed WaitSwapchainImage; duplicate Wait before ReleaseSwapchainImage is forbidden"
                ),
            });
        }
        match self.slots[front as usize] {
            SwapchainSlotState::AcquiredByApp => {
                self.front_waited = true;
                Ok(WaitSlotStatus::Ready(front))
            }
            SwapchainSlotState::InFlightConsumer => Ok(WaitSlotStatus::PendingConsumer(front)),
            other => Err(RenderRpcError::InvalidSlotTransition {
                detail: format!("front slot {front} is in unexpected state {other:?}"),
            }),
        }
    }

    /// 同步立即等待队首已获取槽位（仅当队首已脱离下游消费时成功）。
    pub fn wait_acquired(&mut self) -> Result<u32, RenderRpcError> {
        match self.try_wait_acquired()? {
            WaitSlotStatus::Ready(front) => Ok(front),
            WaitSlotStatus::PendingConsumer(front) => Err(RenderRpcError::InvalidSlotTransition {
                detail: format!(
                    "front slot {front} is still in InFlightConsumer and not yet writable"
                ),
            }),
        }
    }

    /// `ReleaseSwapchainImage`：仅在队首已完成 `wait` 后将其从 `AcquiredByApp` 推进到 `ReleasedReady`，
    /// 绝不提前退回 `Free`。若此前存在未被 `EndFrame` 提交的旧 `ReleasedReady` 槽位，则回收旧槽位为 `Free`。
    pub fn release(&mut self) -> Result<u32, RenderRpcError> {
        let Some(&front) = self.acquired_fifo.front() else {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: "no AcquiredByApp slot available for Release".to_owned(),
            });
        };
        if !self.front_waited {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: format!(
                    "front slot {front} has not completed WaitSwapchainImage; ReleaseSwapchainImage is forbidden"
                ),
            });
        }
        let idx = self.acquired_fifo.pop_front().unwrap_or(front);
        self.front_waited = false;
        if self.slots[idx as usize] != SwapchainSlotState::AcquiredByApp {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: format!("slot {idx} is not in AcquiredByApp state"),
            });
        }
        if let Some(prev_ready) = self.latest_released.take()
            && self.slots[prev_ready as usize] == SwapchainSlotState::ReleasedReady
        {
            self.slots[prev_ready as usize] = SwapchainSlotState::Free;
        }
        self.slots[idx as usize] = SwapchainSlotState::ReleasedReady;
        self.latest_released = Some(idx);
        Ok(idx)
    }

    /// 检查当前是否存在可供 `EndFrame` 锁定提交的 `ReleasedReady` 槽位。
    pub fn has_released_ready(&self) -> bool {
        self.latest_released.is_some_and(|idx| {
            self.slots.get(idx as usize) == Some(&SwapchainSlotState::ReleasedReady)
        })
    }

    /// `EndFrame`：将最新 `ReleasedReady` 槽位锁定为 `InFlightConsumer` 交给编码或直连显示消费。
    pub fn lock_for_end_frame(&mut self) -> Result<u32, RenderRpcError> {
        let Some(idx) = self.latest_released.take() else {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: "no ReleasedReady image slot available for EndFrame".to_owned(),
            });
        };
        if self.slots[idx as usize] != SwapchainSlotState::ReleasedReady {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: format!("slot {idx} is not in ReleasedReady state"),
            });
        }
        self.slots[idx as usize] = SwapchainSlotState::InFlightConsumer;
        self.in_flight_fifo.retain(|&i| i != idx);
        self.in_flight_fifo.push_back(idx);
        Ok(idx)
    }

    /// 下游消费完成后显式归还：若该槽位已被应用提前 `acquire` 预约则移交为 `AcquiredByApp`，否则归还为 `Free`。
    pub fn complete_consume(&mut self, slot_index: u32) -> Result<(), RenderRpcError> {
        let Some(slot) = self.slots.get_mut(slot_index as usize) else {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: format!("slot index {slot_index} out of bounds"),
            });
        };
        if *slot != SwapchainSlotState::InFlightConsumer {
            return Err(RenderRpcError::InvalidSlotTransition {
                detail: format!(
                    "slot {slot_index} is not in InFlightConsumer state and cannot return to Free"
                ),
            });
        }
        self.in_flight_fifo.retain(|&i| i != slot_index);
        if self.acquired_fifo.contains(&slot_index) {
            *slot = SwapchainSlotState::AcquiredByApp;
        } else {
            *slot = SwapchainSlotState::Free;
        }
        Ok(())
    }

    /// `xrEndSession` 会话停止重置：清空应用侧未提交的 `AcquiredByApp` / `ReleasedReady` 槽位与预约队列，
    /// 保留仍在下游 GPU 读取中的 `InFlightConsumer` 槽位待 `complete_consume` 自然归还为 `Free`。
    pub fn reset_for_end_session(&mut self) {
        self.acquired_fifo.clear();
        self.front_waited = false;
        self.latest_released = None;
        for slot in &mut self.slots {
            if matches!(
                *slot,
                SwapchainSlotState::AcquiredByApp | SwapchainSlotState::ReleasedReady
            ) {
                *slot = SwapchainSlotState::Free;
            }
        }
    }
}
