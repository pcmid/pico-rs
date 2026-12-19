use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pico_ipc::control::{
    DaemonStateView, DiagnosticLogEntry, DiagnosticLogLevel, HostCapabilities,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::config::HostConnectPolicy;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::abr::{AbrDecision, AbrSignalSample};
use crate::audio::AudioIoBackend;
use crate::capabilities::PhysicalDisplayInfo;
use crate::clipboard::ClipboardBackend;
use crate::connection_slot::{PhysicalStreamResize, VirtualDisplayCleanup};
use crate::daemon_core::{
    DEFAULT_PCH_HANDOVER_TIMEOUT, DEFAULT_WIRELESS_CONFIRM_TIMEOUT, GuiLaunchSpec,
};
use crate::desktop_capture::DesktopCaptureConfig;
use crate::desktop_input::DesktopInputBackend;
use crate::host_input_capture::CustomHostCaptureBackend;
use crate::openxr_ipc::{FrameConsumeMode, SubmittedOpenXrFrame, SwapchainAllocMode};
use crate::openxr_runtime::OpenXrRuntimeSwitcher;
use crate::protocol_session::{
    DEFAULT_CH0_KEEPALIVE_INTERVAL, DEFAULT_HEADSET_DIAL_TIMEOUT, DEFAULT_SESSION_INBOUND_TIMEOUT,
};
use crate::tray::{TrayAction, TrayBackend, TrayMenuSnapshot};
use crate::virtual_display::VirtualOutputProvider;
use crate::wireless_stream::{DesktopFrameProviderFactory, VrStereoEncodeConfig};

/// 生产环境下宿主机本地剪贴板默认周期采样间隔。
pub const DEFAULT_CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 供 `DaemonCore` 运行时单任务事件循环接收的外部控制指令（测试与托盘共用）。
pub enum RuntimeControlCommand {
    PushDiagnosticLog(DiagnosticLogEntry),
    PushDiagnosticLogBurst(Vec<DiagnosticLogEntry>),
    SetClientLogLevel {
        client_id: u64,
        level: DiagnosticLogLevel,
        reply: oneshot::Sender<bool>,
    },
    TriggerTrayAction(TrayAction),
    QueryTraySnapshot(oneshot::Sender<TrayMenuSnapshot>),
    QueryGuiSupervisorStats(oneshot::Sender<(u64, u64, bool)>),
    QueryGuiChildPid(oneshot::Sender<Option<u32>>),
    QueryActiveGuiClients(oneshot::Sender<usize>),
    QuerySecurityStats(oneshot::Sender<crate::daemon_core::CoreSecurityStats>),
    QueryAudioBridgeStats(oneshot::Sender<crate::audio::AudioBridgeStats>),
    QueryHeldOpenXrFds(oneshot::Sender<usize>),
    CompleteOpenXrConsume {
        session_id: u64,
        swapchain_id: u64,
        slot_index: u32,
        reply: oneshot::Sender<Result<(), pico_ipc::render::RenderRpcError>>,
    },
    PollLocalClipboard(oneshot::Sender<Result<bool, String>>),
    TriggerDownlinkAudioCapture {
        pcm: Vec<u8>,
        reply: oneshot::Sender<usize>,
    },
    EvaluateAbrSample {
        sample: AbrSignalSample,
        reply: oneshot::Sender<AbrDecision>,
    },
    QueryDesktopWorkerBitrates(oneshot::Sender<std::collections::BTreeMap<String, u32>>),
    EmitAutoRatePanelNow,
    PublishSnapshotNow(oneshot::Sender<u64>),
    PublishTrackingTelemetryNow,
    ExitVrStreamingToDesktop(oneshot::Sender<Result<(), String>>),
    Shutdown,
}

/// 可完全依赖注入的 `pico-agent` 运行时配置（生产与 `TempDir` 集成测试共用同一套运行时）。
pub struct AgentRuntimeConfig {
    pub runtime_paths: RuntimePaths,
    /// 可选的容器直通回退状态目录（如 `$XDG_STATE_HOME/pico-rs`，默认 `~/.local/state/pico-rs`）；
    /// 启用时将在该 `0700` 目录下额外监听等效 `openxr.sock` 并在停服时同步清理。
    /// `AgentRuntimeConfig::production()` 默认为 `None`（由 `pico-agent` 二进制入口显式注入环境路径），
    /// 确保隔离 `TempDir` 测试绝不触碰宿主机真实的 `~/.local/state/pico-rs`。
    pub openxr_state_paths: Option<RuntimePaths>,
    pub config_file_path: Option<PathBuf>,
    pub initial_connect_policy: Option<HostConnectPolicy>,
    pub main_tcp_bind: SocketAddr,
    pub manual_probe_bind: SocketAddr,
    pub enable_udp_discovery: bool,
    pub enable_mdns_discovery: bool,
    pub enable_ksni_tray: bool,
    pub advertise_ipv4_override: Option<Ipv4Addr>,
    pub gui_launch_spec: GuiLaunchSpec,
    pub dial_timeout: Duration,
    pub wireless_confirm_timeout: Duration,
    pub pch_handover_timeout: Duration,
    pub ch0_keepalive_interval: Duration,
    pub clock_sync_steady_interval: Duration,
    pub session_inbound_timeout: Duration,
    pub clipboard_poll_interval: Duration,
    pub swapchain_alloc_mode: SwapchainAllocMode,
    pub frame_consume_mode: FrameConsumeMode,
    pub host_capabilities_override: Option<HostCapabilities>,
    /// 是否将 `probe_host_capabilities()` 放入后台异步执行，避免阻塞 `gui.sock` 冷启动监听。
    /// 独立守护进程（`pico-agent` 二进制入口）开启此项以实现毫秒级就绪并在探测完成后主动广播快照。
    pub async_capability_probe: bool,
    pub openxr_switcher: Option<OpenXrRuntimeSwitcher>,
    pub clipboard_backend: Option<Box<dyn ClipboardBackend>>,
    pub audio_backend: Option<Box<dyn AudioIoBackend>>,
    pub tray_backend: Option<Box<dyn TrayBackend>>,
    pub virtual_display_cleanup: Option<Arc<dyn VirtualDisplayCleanup>>,
    /// Optional explicit standard dynamic virtual display provider (for isolated tests or custom
    /// compositor backends). When `None` and `enable_auto_virtual_display_probe` is `true`, the
    /// runtime probes standard unprivileged backends (`ScreenCast` `VIRTUAL`, Hyprland/Sway IPC).
    pub virtual_display_provider: Option<Arc<dyn VirtualOutputProvider>>,
    /// Whether to auto-detect a standard unprivileged virtual output provider from probed host
    /// capabilities in production. Isolated tests that do not test ambient compositor IPC can
    /// disable this or inject `virtual_display_provider`.
    pub enable_auto_virtual_display_probe: bool,
    pub openxr_frame_tx: Option<mpsc::Sender<SubmittedOpenXrFrame>>,
    pub physical_stream_resize_tx: Option<mpsc::Sender<PhysicalStreamResize>>,
    pub physical_displays_override: Option<Vec<PhysicalDisplayInfo>>,
    pub vr_encode_config: VrStereoEncodeConfig,
    pub desktop_frame_provider_factory: Option<DesktopFrameProviderFactory>,
    pub desktop_capture_config: DesktopCaptureConfig,
    pub desktop_input_backend: Option<Box<dyn DesktopInputBackend + Send>>,
    /// Whether to automatically start real cross-compositor host input capture (`HostInputCapture`)
    /// in production; isolated tests should disable this or inject `host_input_capture_backend`.
    pub enable_host_input_capture: bool,
    pub host_input_capture_backend: Option<Box<dyn CustomHostCaptureBackend>>,
    pub shm_name: String,
    #[cfg(test)]
    pub(crate) simulate_unresponsive_dial: bool,
}

impl AgentRuntimeConfig {
    pub fn production(runtime_paths: RuntimePaths) -> Self {
        let config_file_path = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|h| h.join(".config"))
            })
            .map(|dir| dir.join("pico-rs").join("agent_config.json"));

        let gui_launch_spec = GuiLaunchSpec::for_runtime_paths(&runtime_paths);

        Self {
            runtime_paths,
            openxr_state_paths: None,
            config_file_path,
            initial_connect_policy: None,
            main_tcp_bind: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
            manual_probe_bind: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
            enable_udp_discovery: true,
            enable_mdns_discovery: true,
            enable_ksni_tray: true,
            advertise_ipv4_override: None,
            gui_launch_spec,
            dial_timeout: DEFAULT_HEADSET_DIAL_TIMEOUT,
            wireless_confirm_timeout: DEFAULT_WIRELESS_CONFIRM_TIMEOUT,
            pch_handover_timeout: DEFAULT_PCH_HANDOVER_TIMEOUT,
            ch0_keepalive_interval: DEFAULT_CH0_KEEPALIVE_INTERVAL,
            clock_sync_steady_interval: crate::protocol_session::CLOCK_SYNC_STEADY_INTERVAL,
            session_inbound_timeout: DEFAULT_SESSION_INBOUND_TIMEOUT,
            clipboard_poll_interval: DEFAULT_CLIPBOARD_POLL_INTERVAL,
            swapchain_alloc_mode: SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 },
            frame_consume_mode: FrameConsumeMode::DeferredAutoDrain,
            host_capabilities_override: None,
            async_capability_probe: false,
            openxr_switcher: None,
            clipboard_backend: None,
            audio_backend: None,
            tray_backend: None,
            virtual_display_cleanup: None,
            virtual_display_provider: None,
            enable_auto_virtual_display_probe: true,
            openxr_frame_tx: None,
            physical_stream_resize_tx: None,
            physical_displays_override: None,
            vr_encode_config: VrStereoEncodeConfig::default(),
            desktop_frame_provider_factory: None,
            desktop_capture_config: DesktopCaptureConfig::default(),
            desktop_input_backend: None,
            enable_host_input_capture: true,
            host_input_capture_backend: None,
            shm_name: "pico-tracking-v2".to_owned(),
            #[cfg(test)]
            simulate_unresponsive_dial: false,
        }
    }
}

/// 已启动的 `pico-agent` 运行时句柄。
pub struct AgentRuntimeHandle {
    pub runtime_paths: RuntimePaths,
    pub openxr_state_socket: Option<PathBuf>,
    pub main_tcp_addr: SocketAddr,
    pub manual_probe_addr: SocketAddr,
    pub advertise_ipv4: Ipv4Addr,
    pub service_id: String,
    pub state_rx: watch::Receiver<Arc<DaemonStateView>>,
    pub control_tx: mpsc::Sender<RuntimeControlCommand>,
    pub media_gate: Arc<crate::media_gate::MediaSessionGate>,
    pub shm_writer: Arc<TrackingShmWriter>,
    pub(super) stopped_rx: watch::Receiver<bool>,
    pub(super) loop_handle: JoinHandle<()>,
}

impl AgentRuntimeHandle {
    /// 等待主事件循环自行完成优雅关闭（例如收到 `ControlCommand::ShutdownAgent` 或托盘退出指令）。
    pub async fn wait_stopped(&mut self) {
        if *self.stopped_rx.borrow() {
            return;
        }
        while self.stopped_rx.changed().await.is_ok() {
            if *self.stopped_rx.borrow() {
                return;
            }
        }
    }

    pub async fn shutdown(self) {
        let _ = self.control_tx.send(RuntimeControlCommand::Shutdown).await;
        let _ = self.loop_handle.await;
    }
}
