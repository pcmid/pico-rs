mod clock_sync;
mod inbound_probe;
mod tcp_io;
mod transport_handle;

use std::time::Duration;

use pico_protocol::messages::{
    DEFAULT_APP_VERSION_CODE, DEFAULT_APP_VERSION_NAME, DEFAULT_SERVICE_VERSION, DeviceInfo,
    PicoConnectAppInfo, ServiceInfo, ServiceType,
};
use rand::RngCore;

use crate::discovery::local_hostname;

const LOG_TARGET: &str = module_path!();

pub use clock_sync::{
    CLOCK_SYNC_STEP_THRESHOLD_NS, CLOCK_SYNC_WINDOW_SIZE, ClockSyncMeasurement, ClockSyncTracker,
};
pub use inbound_probe::{
    GuardedSessionInfo, InboundProbeContext, PreHandshakedInboundState, ProbedInboundTcp,
    probe_inbound_tcp_handshake,
};
pub use tcp_io::{
    attach_tcp_stream, attach_tcp_stream_with_initial_buf, connect_headset_tcp_with_timeout,
    dial_headset_tcp, dial_headset_tcp_with_timeout,
};
#[cfg(test)]
pub(crate) use transport_handle::MockOutboundReceiver;
pub use transport_handle::{
    ActiveTransportHandle, ClockSyncSentStamp, ControlOutboundItem, MediaOutboundItem,
    SendQueueMetrics, SendQueueSnapshot, TransportInboundEvent,
};

/// 默认 Ch0 保活周期（1 Hz，与阶段 1 实测一致）。
pub const DEFAULT_CH0_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// 稳态 Ch0 `ClockSyncRequest` 发送周期（10 秒 / 0.1 Hz，对齐官方 `clock_synchronization.cpp`）。
pub const CLOCK_SYNC_STEADY_INTERVAL: Duration = Duration::from_secs(10);

/// 建连初期快速收敛的 `ClockSyncRequest` 样本数（前 3 次按保活节拍快速采样，之后切至 10 秒稳态周期）。
pub const CLOCK_SYNC_INITIAL_BURST_SAMPLES: u64 = 3;

/// 入站 TCP 连接在替换活跃会话前完成 `PRC1` + 首条 `Ch0` 握手帧预检的超时上限。
pub const DEFAULT_INBOUND_HANDSHAKE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// 流媒体 TCP 套接字 DSCP 34 (AF41) 对应的 `IP_TOS` / `IPV6_TCLASS` 字节值 (`34 << 2 = 0x88`)。
pub const STREAMING_TCP_DSCP_AF41_TOS: i32 = 0x88;

/// Linux 内核 TCP 半开检测参数（总探测耗时约 13s，未确认写超时 15s）。
pub const DEFAULT_TCP_KEEPIDLE_SECS: i32 = 5;
pub const DEFAULT_TCP_KEEPINTVL_SECS: i32 = 2;
pub const DEFAULT_TCP_KEEPCNT: i32 = 4;
pub const DEFAULT_TCP_USER_TIMEOUT_MS: i32 = 15_000;

/// 应用层会话入站静默超时阈值：连续超过该时长未收到对端任何 TCP 帧时主动断连清理。
pub const DEFAULT_SESSION_INBOUND_TIMEOUT: Duration = Duration::from_secs(15);

/// 主动反向 TCP 拨号头显的默认连接超时上限，防止不可达地址无限期挂死拨号任务。
pub const DEFAULT_HEADSET_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// 高优控制出站队列与可背压媒体出站队列容量。
pub const DEFAULT_CONTROL_OUTBOUND_CAPACITY: usize = 256;
pub const DEFAULT_MEDIA_OUTBOUND_CAPACITY: usize = 256;

/// 使用 `rand` 生成 8 字节 `PRC1` 重连令牌。
pub fn generate_prc1_token() -> [u8; 8] {
    let mut token = [0u8; 8];
    rand::rng().fill_bytes(&mut token);
    token
}

pub fn build_host_device_info(service_id: &str) -> DeviceInfo {
    DeviceInfo {
        device_id: service_id.to_owned(),
        device_name: local_hostname(),
        // S10 / S10b 实证：头显端仅在 PC 上报 "Windows" / "win32" 时解锁桌面 + VR 双模式入口
        device_os_type: "Windows".to_owned(),
        device_version: "20.6.7".to_owned(),
    }
}

pub fn build_host_service_info(service_id: &str) -> ServiceInfo {
    ServiceInfo {
        service_id: service_id.to_owned(),
        service_name: local_hostname(),
        service_version: DEFAULT_SERVICE_VERSION.to_owned(),
        service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
    }
}

pub fn build_host_app_info() -> PicoConnectAppInfo {
    build_host_app_info_with_gpu(None)
}

pub fn build_host_app_info_with_gpu(gpu_name: Option<&str>) -> PicoConnectAppInfo {
    PicoConnectAppInfo {
        app_version_code: DEFAULT_APP_VERSION_CODE,
        app_version_name: DEFAULT_APP_VERSION_NAME.to_owned(),
        platform_type: "win32".to_owned(),
        platform_version_name: "Windows 10.0.22631".to_owned(),
        cpu_model: std::env::consts::ARCH.to_owned(),
        memory_size: String::new(),
        graphics_card: gpu_name.unwrap_or_default().to_owned(),
    }
}

#[cfg(test)]
use std::os::fd::AsRawFd;
#[cfg(test)]
use std::time::Instant;

#[cfg(test)]
use bytes::BytesMut;
#[cfg(test)]
use pico_ipc::time::MonotonicNs;
#[cfg(test)]
use pico_protocol::frame::try_decode_mux_frame;
#[cfg(test)]
use pico_protocol::messages::ClockSyncRequest;
#[cfg(test)]
use tokio::io::AsyncReadExt;
#[cfg(test)]
use tokio::net::TcpStream;
#[cfg(test)]
use tokio::sync::mpsc;

#[cfg(test)]
use crate::connection_slot::ConnId;

#[cfg(test)]
use self::tcp_io::configure_tcp_socket;

#[cfg(test)]
mod tests;
