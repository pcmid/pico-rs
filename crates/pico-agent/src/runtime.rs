use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pico_ipc::control::{
    DaemonStateView, DiagnosticLogEntry, DiagnosticLogLevel, HostCapabilities,
};
use pico_ipc::runtime_dir::{RuntimePaths, SingleInstanceLock};
use pico_ipc::shm::TrackingShmWriter;
use pico_protocol::config::HostConnectPolicy;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::abr::{AbrDecision, AbrSignalSample};
use crate::audio::{AudioBridge, AudioIoBackend};
use crate::capabilities::{PhysicalDisplayInfo, probe_host_capabilities_and_gpu_name};
use crate::clipboard::{ClipboardBackend, ClipboardError, ClipboardSyncController};
use crate::connection_slot::{PhysicalStreamResize, VirtualDisplayCleanup};
use crate::daemon_core::{
    DEFAULT_PCH_HANDOVER_TIMEOUT, DEFAULT_WIRELESS_CONFIRM_TIMEOUT, DaemonCore,
    DesktopCursorStyleUpdate, GuiEventAction, GuiLaunchSpec, GuiSupervisor, HostConfigStore,
    VirtualDisplayAsyncCompleted, WirelessConfirmTimeoutEvent,
};
use crate::desktop_capture::DesktopCaptureConfig;
use crate::desktop_input::{DesktopInputBackend, DesktopInputInjector};
use crate::discovery::{
    DiscoveryEvent, MdnsDiscoveryConfig, MdnsServiceHandle, UdpDiscoveryConfig,
    detect_local_lan_ipv4, spawn_manual_probe_server, spawn_mdns_discovery, spawn_udp_discovery,
};
use crate::gui_ipc::{GuiCommandReply, GuiServerEvent, spawn_gui_ipc_server};
use crate::host_input_capture::{
    CustomHostCaptureBackend, HostInputCapture, HostInputCaptureEvent,
    new_split_host_input_event_channels,
};
use crate::openxr_ipc::{
    FrameConsumeMode, RenderServerEvent, SubmittedOpenXrFrame, SwapchainAllocMode,
    spawn_openxr_ipc_servers,
};
use crate::openxr_runtime::OpenXrRuntimeSwitcher;
use crate::protocol_session::{
    DEFAULT_CH0_KEEPALIVE_INTERVAL, DEFAULT_HEADSET_DIAL_TIMEOUT,
    DEFAULT_INBOUND_HANDSHAKE_PROBE_TIMEOUT, DEFAULT_SESSION_INBOUND_TIMEOUT, ProbedInboundTcp,
    TransportInboundEvent, attach_tcp_stream, attach_tcp_stream_with_initial_buf,
    connect_headset_tcp_with_timeout, generate_prc1_token, probe_inbound_tcp_handshake,
};
use crate::tray::{KsniTrayBackend, TrayAction, TrayBackend, TrayController, TrayMenuSnapshot};
use crate::udp_probe::UdpProbeStatsUpdate;
use crate::virtual_display::VirtualOutputProvider;
use crate::wireless_stream::{
    CompletedOpenXrConsume, DesktopFrameProviderFactory, VrStereoEncodeConfig,
    WirelessStreamTelemetryUpdate,
};

/// 生产环境下宿主机本地剪贴板默认周期采样间隔。
pub const DEFAULT_CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(500);

struct ClipboardReadCompleted {
    session_gen: u64,
    write_epoch: u64,
    result: Result<Vec<pico_protocol::clipboard::RawClipboardCandidate>, ClipboardError>,
    reply: Option<oneshot::Sender<Result<bool, String>>>,
}

struct ClipboardWriteCompleted {
    session_gen: u64,
    normalized: pico_protocol::clipboard::NormalizedClipboard,
    result: Result<(), ClipboardError>,
}

struct BackgroundDialCompleted {
    epoch: u64,
    target: SocketAddr,
    result: Result<tokio::net::TcpStream, std::io::Error>,
    manual_reply: Option<oneshot::Sender<GuiCommandReply>>,
}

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

async fn dial_headset_with_config(
    target: SocketAddr,
    dial_timeout: Duration,
    #[cfg(test)] simulate_unresponsive_dial: bool,
) -> Result<tokio::net::TcpStream, std::io::Error> {
    #[cfg(test)]
    if simulate_unresponsive_dial && target.port() == 1 {
        return tokio::time::timeout(dial_timeout, std::future::pending::<std::io::Result<tokio::net::TcpStream>>())
            .await
            .unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("simulated unresponsive headset TCP connect to {target} timed out after {dial_timeout:?}"),
                ))
            });
    }
    connect_headset_tcp_with_timeout(target, dial_timeout).await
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
    stopped_rx: watch::Receiver<bool>,
    loop_handle: JoinHandle<()>,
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

/// 启动完整的单任务零内部 `Mutex` `pico-agent` 运行时（双 Socket 服务端 + 发现监听 + 反向建连 + `ksni` 托盘 + GUI 监护）。
pub async fn start_agent_runtime(
    config: AgentRuntimeConfig,
) -> Result<AgentRuntimeHandle, Box<dyn std::error::Error + Send + Sync>> {
    config.runtime_paths.ensure_secure_dir()?;

    let shm_writer = Arc::new(TrackingShmWriter::create(&config.shm_name)?);
    let (mut core, state_rx) = DaemonCore::new(Arc::clone(&shm_writer));

    if let Some(cfg_path) = config.config_file_path {
        core.config_store = HostConfigStore::load_or_default(cfg_path)?;
    }
    if let Some(policy) = config.initial_connect_policy {
        core.config_store.connect_policy = policy;
    }
    core.sync_vr_encode_config_from_streaming();
    core.gui_supervisor = GuiSupervisor::with_launch_spec(config.gui_launch_spec);
    core.wireless_confirm_timeout = config.wireless_confirm_timeout;
    core.set_pch_handover_timeout(config.pch_handover_timeout);
    core.set_session_inbound_timeout(config.session_inbound_timeout);
    core.swapchain_alloc_mode = config.swapchain_alloc_mode;
    core.frame_consume_mode = config.frame_consume_mode;
    let has_custom_switcher = config.openxr_switcher.is_some();
    if let Some(switcher) = config.openxr_switcher {
        core.openxr_switcher = switcher;
    }
    let switcher_matches_config_dir = core
        .config_store
        .config_path()
        .and_then(std::path::Path::parent)
        == core.openxr_switcher.pico_manifest_path().parent();
    let watch_openxr_disk_state = has_custom_switcher || switcher_matches_config_dir;
    if watch_openxr_disk_state {
        core.poll_openxr_runtime_disk_state();
    }
    if let Some(clip_backend) = config.clipboard_backend {
        core.clipboard_sync =
            ClipboardSyncController::new(clip_backend, Arc::clone(&core.media_gate));
    }
    core.enable_async_clipboard_io();
    if let Some(audio_backend) = config.audio_backend {
        core.audio_bridge = AudioBridge::new(audio_backend, Arc::clone(&core.media_gate));
    }
    core.audio_bridge.update_policy_with_volume(
        core.config_store.streaming.audio_output,
        core.config_store.streaming.audio_mic_enabled,
        core.config_store.streaming.audio_mic_volume_pct,
    );
    let has_external_frame_consumer = config.openxr_frame_tx.is_some();
    core.set_virtual_display_cleanup(config.virtual_display_cleanup);
    core.set_auto_virtual_display_probe(config.enable_auto_virtual_display_probe);
    if let Some(provider) = config.virtual_display_provider {
        core.set_virtual_display_provider(Some(provider));
    }
    core.set_openxr_frame_tx(config.openxr_frame_tx);
    core.set_physical_stream_resize_tx(config.physical_stream_resize_tx);
    core.set_physical_displays_override(config.physical_displays_override);
    if config.vr_encode_config != VrStereoEncodeConfig::default() {
        core.set_vr_encode_config(config.vr_encode_config);
    }
    core.set_desktop_frame_provider_factory(config.desktop_frame_provider_factory);
    core.set_desktop_capture_config(config.desktop_capture_config);
    if let Some(input_backend) = config.desktop_input_backend {
        core.set_desktop_input_injector(DesktopInputInjector::with_backend(input_backend));
    }

    let (
        host_capture_sink,
        mut host_capture_crit_rx,
        mut host_capture_motion_rx,
        host_capture_motion_slot,
    ) = new_split_host_input_event_channels(4);
    if let Some(custom_capture) = config.host_input_capture_backend {
        match HostInputCapture::spawn_custom(custom_capture, Arc::new(host_capture_sink)) {
            Ok(capture) => core.set_host_input_capture(Some(capture)),
            Err(err) => {
                tracing::warn!(%err, "failed to start injected custom host input capture backend");
            }
        }
    } else if config.enable_host_input_capture {
        let cursor_pos = core.host_cursor_position_handle();
        match HostInputCapture::spawn_auto(Arc::new(host_capture_sink), cursor_pos) {
            Ok(capture) => core.set_host_input_capture(Some(capture)),
            Err(err) => {
                tracing::warn!(%err, "failed to start Linux evdev host input capture worker");
            }
        }
    }

    let (caps_probe_tx, mut caps_probe_rx) = mpsc::channel::<(HostCapabilities, Option<String>)>(1);
    let mut caps_probe_pending = if let Some(caps) = config.host_capabilities_override {
        core.host_capabilities = caps;
        core.refresh_auto_virtual_display_manager();
        false
    } else if config.async_capability_probe {
        tokio::task::spawn_blocking(move || {
            let _ = caps_probe_tx.blocking_send(probe_host_capabilities_and_gpu_name());
        });
        true
    } else {
        let (caps, gpu_name) = probe_host_capabilities_and_gpu_name();
        core.host_capabilities = caps;
        core.host_gpu_name = gpu_name;
        core.refresh_auto_virtual_display_manager();
        false
    };

    let service_id = core.service_id.clone();
    let media_gate = Arc::clone(&core.media_gate);

    // 1. 绑定主 TCP 监听端口与 19 字节手动探测 TCP 监听端口
    let main_tcp_listener = TcpListener::bind(config.main_tcp_bind).await?;
    let main_tcp_addr = main_tcp_listener.local_addr()?;

    let (discovery_tx, mut discovery_rx) = mpsc::channel::<DiscoveryEvent>(128);
    let (manual_probe_addr, manual_probe_task) = spawn_manual_probe_server(
        config.manual_probe_bind,
        service_id.clone(),
        discovery_tx.clone(),
    )
    .await?;

    let advertise_ipv4 = config
        .advertise_ipv4_override
        .unwrap_or_else(detect_local_lan_ipv4);
    core.set_manual_detect_endpoint(Some(format!(
        "{advertise_ipv4}:{}",
        manual_probe_addr.port()
    )));

    // 2. 初始化 ksni 系统托盘（无 D-Bus 托盘宿主时优雅降级不报错）或使用测试注入托盘后端
    let (tray_action_tx, mut tray_action_rx) = mpsc::channel::<TrayAction>(32);
    if let Some(custom_tray) = config.tray_backend {
        let view = core.build_current_state_view();
        core.tray_controller = TrayController::new(custom_tray, &view);
    } else if config.enable_ksni_tray {
        let view = core.build_current_state_view();
        let ksni_backend =
            KsniTrayBackend::spawn_or_degrade(TrayMenuSnapshot::from_state(&view), tray_action_tx)
                .await;
        core.tray_controller = TrayController::new(Box::new(ksni_backend), &view);
    }

    // 3. 启动可选 UDP 61537 广播与 `mdns-sd` `_picoxrss2._tcp.local.` 服务（不可用时优雅降级）
    let mut aux_tasks: Vec<JoinHandle<()>> = vec![manual_probe_task];
    if config.enable_udp_discovery {
        let udp_cfg = UdpDiscoveryConfig::default_lan(service_id.clone(), main_tcp_addr.port());
        match spawn_udp_discovery(udp_cfg, discovery_tx.clone()).await {
            Ok((_, h)) => aux_tasks.push(h),
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "UDP 61537 broadcast discovery failed to start; continuing in degraded mode"
                );
            }
        }
    }
    let mdns_handle: Option<MdnsServiceHandle> = if config.enable_mdns_discovery {
        let mdns_cfg = MdnsDiscoveryConfig::default_lan(
            service_id.clone(),
            advertise_ipv4,
            main_tcp_addr.port(),
        );
        match spawn_mdns_discovery(mdns_cfg, discovery_tx.clone()) {
            Ok(h) => Some(h),
            Err(err) => {
                tracing::warn!(%err, "mdns-sd _picoxrss2._tcp.local. failed to start; continuing in degraded mode");
                None
            }
        }
    } else {
        None
    };

    // 4. 启动双 Socket IPC 服务端（gui.sock 与 openxr.sock）
    let (gui_tx, mut gui_rx) = mpsc::channel::<GuiServerEvent>(256);
    let gui_task =
        spawn_gui_ipc_server(&config.runtime_paths.gui_socket(), state_rx.clone(), gui_tx).await?;
    aux_tasks.push(gui_task);

    let (render_tx, mut render_rx) = mpsc::channel::<RenderServerEvent>(256);
    let primary_openxr_socket = config.runtime_paths.openxr_socket();
    let candidate_state_socket = config
        .openxr_state_paths
        .as_ref()
        .and_then(|state_paths| {
            let state_sock = state_paths.openxr_socket();
            if same_socket_location(&primary_openxr_socket, &state_sock) {
                return None;
            }
            if let Err(err) = state_paths.ensure_secure_dir_with_parents() {
                tracing::warn!(
                    dir = %state_paths.base_dir().display(),
                    ?err,
                    "failed to prepare 0700 state directory for container openxr.sock fallback; continuing with primary runtime socket only"
                );
                return None;
            }
            let lock_path = state_paths.openxr_state_lock();
            match SingleInstanceLock::acquire(&lock_path) {
                Ok(lock) => Some((state_sock, lock)),
                Err(err) => {
                    tracing::warn!(
                        lock = %lock_path.display(),
                        state_socket = %state_sock.display(),
                        ?err,
                        "container fallback openxr.sock state directory is already locked by another active pico-agent; keeping existing state socket untouched and listening on primary runtime socket only"
                    );
                    None
                }
            }
        });

    let (
        active_openxr_sockets,
        openxr_state_socket,
        openxr_state_lock_guard,
        (render_task, render_shutdown_tx),
    ) = if let Some((state_sock, state_lock)) = candidate_state_socket {
        let dual_sockets = vec![primary_openxr_socket.clone(), state_sock.clone()];
        match spawn_openxr_ipc_servers(&dual_sockets, render_tx.clone()) {
            Ok(server) => (dual_sockets, Some(state_sock), Some(state_lock), server),
            Err(err) => {
                drop(state_lock);
                tracing::warn!(
                    state_socket = %state_sock.display(),
                    ?err,
                    "failed to bind container fallback openxr.sock; falling back to primary runtime openxr.sock only"
                );
                let single = vec![primary_openxr_socket.clone()];
                let server = spawn_openxr_ipc_servers(&single, render_tx)?;
                (single, None, None, server)
            }
        }
    } else {
        let single = vec![primary_openxr_socket.clone()];
        let server = spawn_openxr_ipc_servers(&single, render_tx)?;
        (single, None, None, server)
    };
    aux_tasks.push(render_task);

    // 5. 事件循环内部通道
    let (transport_tx, mut transport_rx) = mpsc::channel::<TransportInboundEvent>(512);
    let (confirm_timeout_tx, mut confirm_timeout_rx) =
        mpsc::channel::<WirelessConfirmTimeoutEvent>(32);
    let (control_tx, mut control_rx) = mpsc::channel::<RuntimeControlCommand>(256);
    core.set_confirm_timeout_tx(confirm_timeout_tx);
    core.clock_sync
        .set_steady_interval(config.clock_sync_steady_interval);
    let (udp_probe_stats_tx, mut udp_probe_stats_rx) = mpsc::channel::<UdpProbeStatsUpdate>(32);
    let (stream_telemetry_tx, mut stream_telemetry_rx) =
        mpsc::channel::<WirelessStreamTelemetryUpdate>(32);
    let (vr_complete_tx, mut vr_complete_rx) = mpsc::channel::<CompletedOpenXrConsume>(64);
    let (cursor_style_tx, mut cursor_style_rx) = mpsc::channel::<DesktopCursorStyleUpdate>(64);
    let (vdisp_op_tx, mut vdisp_op_rx) = mpsc::channel::<VirtualDisplayAsyncCompleted>(32);
    let (dial_done_tx, mut dial_done_rx) = mpsc::channel::<BackgroundDialCompleted>(16);
    core.set_wireless_runtime_channels(udp_probe_stats_tx, stream_telemetry_tx, vr_complete_tx);
    core.set_cursor_style_tx(cursor_style_tx);
    core.set_vdisp_op_tx(vdisp_op_tx);

    // 生产默认异步帧排空任务：当处于 `DeferredAutoDrain` 且未注入外部编码管线 `openxr_frame_tx` 时，
    // 自动挂载后台排空任务，先非阻塞等待每帧内核 `sync_fd` 可读就绪（确认客户端 GPU 写入完毕）后再归还槽位为 `Free`，
    // 防止 3 槽 Swapchain 在第 4 帧死锁，同时不干扰测试显式设置的 `FrameConsumeMode::Deferred` 手动确认路径。
    if config.frame_consume_mode == FrameConsumeMode::DeferredAutoDrain
        && !has_external_frame_consumer
    {
        let (drain_tx, drain_rx) = mpsc::channel::<SubmittedOpenXrFrame>(32);
        core.set_openxr_frame_tx(Some(drain_tx));
        let drain_task = spawn_default_openxr_frame_drainer(drain_rx, control_tx.clone());
        aux_tasks.push(drain_task);
    }

    let keepalive_interval = config.ch0_keepalive_interval;
    let dial_timeout = config.dial_timeout.max(Duration::from_millis(20));
    #[cfg(test)]
    let simulate_unresponsive_dial = config.simulate_unresponsive_dial;
    let clipboard_poll_interval = config
        .clipboard_poll_interval
        .max(Duration::from_millis(10));
    let runtime_paths_for_cleanup = config.runtime_paths.clone();
    let openxr_sockets_for_cleanup = active_openxr_sockets;

    let (clipboard_read_tx, mut clipboard_read_rx) = mpsc::channel::<ClipboardReadCompleted>(32);
    let (clipboard_write_tx, mut clipboard_write_rx) = mpsc::channel::<ClipboardWriteCompleted>(32);
    let (mut tracing_log_rx, tracing_log_dropped, tracing_log_guard) =
        crate::logging::register_diagnostic_log_sink();
    let (stopped_tx, stopped_rx) = watch::channel(false);

    let loop_handle = tokio::spawn(async move {
        let _tracing_log_guard = tracing_log_guard;
        let mut shutdown_by_gui_command = false;
        let mut clipboard_poll_ticker = tokio::time::interval(clipboard_poll_interval);
        clipboard_poll_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clipboard_read_in_flight = false;
        let mut clipboard_write_in_flight = false;
        let mut clipboard_write_epoch: u64 = 0;
        let mut queued_remote_clipboard_write: Option<(
            u64,
            pico_protocol::clipboard::NormalizedClipboard,
        )> = None;
        let mut dial_epoch: u64 = 0;
        let mut active_dial_cancel: Option<oneshot::Sender<()>> = None;
        let (inbound_ready_tx, mut inbound_ready_rx) = mpsc::channel::<ProbedInboundTcp>(16);
        let inbound_probe_sem = Arc::new(tokio::sync::Semaphore::new(8));

        loop {
            let pch_handover_deadline = core
                .next_pch_handover_deadline()
                .map(tokio::time::Instant::from_std);
            let openxr_wait_deadline = core
                .openxr_registry
                .next_wait_deadline()
                .map(tokio::time::Instant::from_std);
            let openxr_session_exit_deadline = core
                .next_openxr_session_exit_deadline()
                .map(tokio::time::Instant::from_std);
            tokio::select! {
                () = async {
                    if let Some(deadline) = pch_handover_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if pch_handover_deadline.is_some() => {
                    core.check_pch_handover_timeout();
                }

                () = async {
                    if let Some(deadline) = openxr_wait_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if openxr_wait_deadline.is_some() => {
                    core.openxr_registry.expire_pending_waits(Instant::now());
                }

                () = async {
                    if let Some(deadline) = openxr_session_exit_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if openxr_session_exit_deadline.is_some() => {
                    core.expire_pending_openxr_session_exit(Instant::now());
                }

                maybe_caps = caps_probe_rx.recv(), if caps_probe_pending => {
                    caps_probe_pending = false;
                    if let Some((probed_caps, gpu_name)) = maybe_caps {
                        core.set_host_capabilities_and_gpu_name(probed_caps, gpu_name);
                    }
                }

                _ = clipboard_poll_ticker.tick() => {
                    if watch_openxr_disk_state {
                        core.poll_openxr_runtime_disk_state();
                    }
                    if !clipboard_read_in_flight
                        && !clipboard_write_in_flight
                        && let Some(session_gen) = core.active_clipboard_poll_session_gen()
                    {
                        clipboard_read_in_flight = true;
                        let backend = core.clipboard_sync.backend_arc();
                        let read_tx = clipboard_read_tx.clone();
                        let write_epoch = clipboard_write_epoch;
                        tokio::task::spawn_blocking(move || {
                            let result = backend.read_candidates();
                            let _ = read_tx.blocking_send(ClipboardReadCompleted {
                                session_gen,
                                write_epoch,
                                result,
                                reply: None,
                            });
                        });
                    }
                }

                Some(read_done) = clipboard_read_rx.recv() => {
                    let is_periodic = read_done.reply.is_none();
                    if is_periodic {
                        clipboard_read_in_flight = false;
                        if read_done.write_epoch != clipboard_write_epoch {
                            continue;
                        }
                    }

                    let active_gen = core.active_authorized_session_gen();
                    let outcome = if active_gen != Some(read_done.session_gen) {
                        Ok(false)
                    } else {
                        match read_done.result {
                            Ok(candidates) => match core
                                .clipboard_sync
                                .on_local_candidates(read_done.session_gen, &candidates)
                            {
                                Ok(crate::clipboard::LocalClipboardOutcome::EmitToPeer(ev)) => {
                                    core.send_ch1_envelope(
                                        &pico_protocol::ch1::Ch1EventEnvelope::Auth(
                                            pico_protocol::ch1::AuthCh1Event::ClipboardUpdate(ev),
                                        ),
                                    );
                                    Ok(true)
                                }
                                Ok(_) => Ok(false),
                                Err(err) => Err(err.to_string()),
                            },
                            Err(err) => {
                                if is_periodic {
                                    tracing::debug!(?err, "periodic host clipboard poll failed");
                                }
                                Err(err.to_string())
                            }
                        }
                    };

                    if let Some(reply) = read_done.reply {
                        let _ = reply.send(outcome);
                    }
                }

                Some(write_done) = clipboard_write_rx.recv() => {
                    clipboard_write_in_flight = false;
                    if let Err(err) = write_done.result {
                        tracing::debug!(?err, "host clipboard write failed; rolling back anti-loopback record");
                        core.clipboard_sync
                            .rollback_remote_applied(write_done.session_gen, &write_done.normalized);
                    }

                    if let Some((next_gen, next_normalized)) = queued_remote_clipboard_write.take()
                        && core.active_clipboard_poll_session_gen() == Some(next_gen)
                    {
                        clipboard_write_in_flight = true;
                        clipboard_write_epoch = clipboard_write_epoch.wrapping_add(1);
                        let backend = core.clipboard_sync.backend_arc();
                        let write_tx = clipboard_write_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let result = backend.write_normalized(&next_normalized);
                            let _ = write_tx.blocking_send(ClipboardWriteCompleted {
                                session_gen: next_gen,
                                normalized: next_normalized,
                                result,
                            });
                        });
                    }
                }

                Some(entry) = tracing_log_rx.recv() => {
                    let overflow_before =
                        tracing_log_dropped.swap(0, std::sync::atomic::Ordering::AcqRel);
                    if overflow_before > 0 {
                        core.record_dropped_diagnostic_logs(overflow_before);
                    }
                    core.push_diagnostic_log(entry);
                    for _ in 0..63 {
                        match tracing_log_rx.try_recv() {
                            Ok(next_entry) => core.push_diagnostic_log(next_entry),
                            Err(_) => break,
                        }
                    }
                    let overflow_after =
                        tracing_log_dropped.swap(0, std::sync::atomic::Ordering::AcqRel);
                    if overflow_after > 0 {
                        core.record_dropped_diagnostic_logs(overflow_after);
                    }
                }

                Some(exit_res) = core.gui_supervisor.wait_for_exit() => {
                    tracing::debug!(?exit_res, "GuiSupervisor reaped pico-gui child exit status");
                }

                Some(tray_action) = tray_action_rx.recv() => {
                    if core.handle_tray_action(tray_action) {
                        break;
                    }
                }

                Ok((stream, peer_addr)) = main_tcp_listener.accept() => {
                    // 新入站 TCP 连接必须在独立预检任务中完成握手预检（受保护态下需完整通过 Ch0 + Ch1 鉴权），
                    // 才允许移交主状态机，防止端口探测或未鉴权连接打断正在推流的会话或无线确认弹窗。
                    match inbound_probe_sem.clone().try_acquire_owned() {
                        Ok(permit) => {
                            let ready_tx = inbound_ready_tx.clone();
                            let probe_ctx = core.inbound_probe_context();
                            tokio::spawn(async move {
                                let _permit = permit;
                                match probe_inbound_tcp_handshake(
                                    stream,
                                    peer_addr,
                                    probe_ctx,
                                    DEFAULT_INBOUND_HANDSHAKE_PROBE_TIMEOUT,
                                )
                                .await
                                {
                                    Ok(probed) => {
                                        let _ = ready_tx.send(probed).await;
                                    }
                                    Err(reason) => {
                                        tracing::debug!(
                                            %peer_addr,
                                            %reason,
                                            "dropped unauthenticated or non-preempting inbound TCP connection without disturbing active session"
                                        );
                                    }
                                }
                            });
                        }
                        Err(_) => {
                            tracing::debug!(
                                %peer_addr,
                                "inbound TCP handshake probe concurrency limit reached; dropping connection"
                            );
                        }
                    }
                }

                Some(probed) = inbound_ready_rx.recv() => {
                    if !core.should_accept_inbound_preemption(&probed) {
                        tracing::warn!(
                            peer_addr = %probed.peer_addr,
                            peer_service_id = ?probed.peer_service_id,
                            peer_device_id = ?probed.peer_device_id,
                            ch1_permission_verified = probed.ch1_permission_verified,
                            "rejected inbound TCP preemption while session or wireless confirm is active"
                        );
                        continue;
                    }
                    dial_epoch = dial_epoch.wrapping_add(1);
                    if let Some(cancel_tx) = active_dial_cancel.take() {
                        let _ = cancel_tx.send(());
                    }
                    let conn_id = core.allocate_conn_id();
                    let prc1 = probed.prc1_token.unwrap_or_else(generate_prc1_token);
                    let prefetched_frames = probed.prefetched_frames;
                    let pre_handshaked = probed.pre_handshaked;
                    let handle = attach_tcp_stream_with_initial_buf(
                        conn_id,
                        probed.stream,
                        probed.peer_addr,
                        prc1,
                        false,
                        keepalive_interval,
                        transport_tx.clone(),
                        probed.leftover_buf,
                    );
                    core.attach_new_transport(handle);
                    if let Some(pre) = pre_handshaked {
                        core.restore_pre_handshaked_ch0(conn_id, pre);
                    }
                    for frame in prefetched_frames {
                        core.handle_transport_event(TransportInboundEvent::Frame {
                            conn_id,
                            frame,
                        });
                    }
                }

                Some(disc_ev) = discovery_rx.recv() => {
                    if let Some(dial_target) = core.handle_discovery_event(disc_ev) {
                        dial_epoch = dial_epoch.wrapping_add(1);
                        if let Some(cancel_tx) = active_dial_cancel.take() {
                            let _ = cancel_tx.send(());
                        }
                        let epoch = dial_epoch;
                        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
                        active_dial_cancel = Some(cancel_tx);
                        let done_tx = dial_done_tx.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = cancel_rx => {}
                                res = dial_headset_with_config(
                                    dial_target,
                                    dial_timeout,
                                    #[cfg(test)]
                                    simulate_unresponsive_dial,
                                ) => {
                                    let _ = done_tx
                                        .send(BackgroundDialCompleted {
                                            epoch,
                                            target: dial_target,
                                            result: res,
                                            manual_reply: None,
                                        })
                                        .await;
                                }
                            }
                        });
                    }
                }

                Some(dial_done) = dial_done_rx.recv() => {
                    if dial_done.epoch != dial_epoch {
                        if let Some(reply) = dial_done.manual_reply {
                            let _ = reply.send(GuiCommandReply::from_result(Err(format!(
                                "manual connect to {} was superseded by a newer connection",
                                dial_done.target
                            ))));
                        }
                        continue;
                    }
                    active_dial_cancel = None;
                    match dial_done.result {
                        Ok(stream) => {
                            let conn_id = core.allocate_conn_id();
                            let prc1 = generate_prc1_token();
                            let handle = attach_tcp_stream(
                                conn_id,
                                stream,
                                dial_done.target,
                                prc1,
                                true,
                                keepalive_interval,
                                transport_tx.clone(),
                            );
                            core.attach_new_transport(handle);
                            if let Some(reply) = dial_done.manual_reply {
                                let _ = reply.send(GuiCommandReply::from_result(Ok(())));
                            }
                        }
                        Err(err) => {
                            if let Some(reply) = dial_done.manual_reply {
                                let _ = reply.send(GuiCommandReply::from_result(Err(format!(
                                    "failed to connect to headset {}: {err}",
                                    dial_done.target
                                ))));
                            } else {
                                tracing::warn!(
                                    target = %dial_done.target,
                                    ?err,
                                    "reverse TCP connect failed after 19-byte manual probe"
                                );
                            }
                        }
                    }
                }

                Some(tr_ev) = transport_rx.recv() => {
                    core.handle_transport_event(tr_ev);
                    let pending_writes = core.take_pending_remote_clipboard_writes();
                    if let Some((session_gen, normalized)) = pending_writes.into_iter().last() {
                        clipboard_write_epoch = clipboard_write_epoch.wrapping_add(1);
                        if clipboard_write_in_flight {
                            queued_remote_clipboard_write = Some((session_gen, normalized));
                        } else {
                            clipboard_write_in_flight = true;
                            let backend = core.clipboard_sync.backend_arc();
                            let write_tx = clipboard_write_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                let result = backend.write_normalized(&normalized);
                                let _ = write_tx.blocking_send(ClipboardWriteCompleted {
                                    session_gen,
                                    normalized,
                                    result,
                                });
                            });
                        }
                    }
                }

                Some(timeout_ev) = confirm_timeout_rx.recv() => {
                    core.handle_wireless_confirm_timeout(timeout_ev);
                }

                Some(gui_ev) = gui_rx.recv() => {
                    match core.handle_gui_event(gui_ev) {
                        GuiEventAction::None => {}
                        GuiEventAction::ManualDial(pending_dial) => {
                            dial_epoch = dial_epoch.wrapping_add(1);
                            if let Some(cancel_tx) = active_dial_cancel.take() {
                                let _ = cancel_tx.send(());
                            }
                            let epoch = dial_epoch;
                            let target = pending_dial.target;
                            let mut reply_opt = Some(pending_dial.reply);
                            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
                            active_dial_cancel = Some(cancel_tx);
                            let done_tx = dial_done_tx.clone();
                            tokio::spawn(async move {
                                tokio::select! {
                                    _ = cancel_rx => {
                                        if let Some(reply) = reply_opt.take() {
                                            let _ = reply.send(GuiCommandReply::from_result(Err(
                                                format!("manual connect to {target} was cancelled by a newer connection"),
                                            )));
                                        }
                                    }
                                    res = dial_headset_with_config(
                                        target,
                                        dial_timeout,
                                        #[cfg(test)]
                                        simulate_unresponsive_dial,
                                    ) => {
                                        let _ = done_tx
                                            .send(BackgroundDialCompleted {
                                                epoch,
                                                target,
                                                result: res,
                                                manual_reply: reply_opt.take(),
                                            })
                                            .await;
                                    }
                                }
                            });
                        }
                        GuiEventAction::ShutdownAfterReply(flushed_rx) => {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), flushed_rx).await;
                            shutdown_by_gui_command = true;
                            break;
                        }
                    }
                }

                Some(render_ev) = render_rx.recv() => {
                    core.handle_render_event(render_ev);
                }

                Some(udp_stats) = udp_probe_stats_rx.recv() => {
                    core.apply_udp_probe_stats(udp_stats);
                }

                Some(cursor_update) = cursor_style_rx.recv() => {
                    core.handle_desktop_cursor_style(cursor_update);
                }

                Some(capture_ev) = host_capture_crit_rx.recv() => {
                    core.handle_host_input_capture_event(capture_ev);
                }

                Some(()) = host_capture_motion_rx.recv() => {
                    while let Ok(crit_ev) = host_capture_crit_rx.try_recv() {
                        core.handle_host_input_capture_event(crit_ev);
                    }
                    if let Some(motion_ev) = host_capture_motion_slot.take_event() {
                        core.handle_host_input_capture_event(HostInputCaptureEvent::InputDevice(
                            motion_ev,
                        ));
                    }
                }

                Some(vdisp_done) = vdisp_op_rx.recv() => {
                    core.handle_virtual_display_async_completed(vdisp_done);
                }

                Some(stream_upd) = stream_telemetry_rx.recv() => {
                    core.apply_wireless_stream_telemetry(stream_upd);
                }

                Some(vr_done) = vr_complete_rx.recv() => {
                    core.complete_vr_openxr_consume(vr_done);
                }

                Some(ctrl) = control_rx.recv() => {
                    match ctrl {
                        RuntimeControlCommand::PushDiagnosticLog(entry) => {
                            core.push_diagnostic_log(entry);
                        }
                        RuntimeControlCommand::PushDiagnosticLogBurst(entries) => {
                            for entry in entries {
                                core.push_diagnostic_log(entry);
                            }
                        }
                        RuntimeControlCommand::SetClientLogLevel { client_id, level, reply } => {
                            let ok = core.set_client_log_level(client_id, level);
                            let _ = reply.send(ok);
                        }
                        RuntimeControlCommand::TriggerTrayAction(action) => {
                            if core.handle_tray_action(action) {
                                break;
                            }
                        }
                        RuntimeControlCommand::QueryTraySnapshot(reply) => {
                            let _ = reply.send(core.current_tray_snapshot().clone());
                        }
                        RuntimeControlCommand::QueryGuiSupervisorStats(reply) => {
                            let running = core.gui_supervisor.is_running();
                            let _ = reply.send((
                                core.gui_supervisor.launch_count(),
                                core.gui_supervisor.reaped_count(),
                                running,
                            ));
                        }
                        RuntimeControlCommand::QueryGuiChildPid(reply) => {
                            let _ = reply.send(core.gui_supervisor.child_pid());
                        }
                        RuntimeControlCommand::QueryActiveGuiClients(reply) => {
                            let _ = reply.send(core.active_gui_client_count());
                        }
                        RuntimeControlCommand::QuerySecurityStats(reply) => {
                            let _ = reply.send(core.security_stats);
                        }
                        RuntimeControlCommand::QueryAudioBridgeStats(reply) => {
                            let _ = reply.send(core.audio_bridge.stats());
                        }
                        RuntimeControlCommand::QueryHeldOpenXrFds(reply) => {
                            let _ = reply.send(core.openxr_registry.total_held_server_fds());
                        }
                        RuntimeControlCommand::CompleteOpenXrConsume {
                            session_id,
                            swapchain_id,
                            slot_index,
                            reply,
                        } => {
                            let res = core.openxr_registry.complete_consume(
                                session_id,
                                swapchain_id,
                                slot_index,
                            );
                            let _ = reply.send(res);
                        }
                        RuntimeControlCommand::PollLocalClipboard(reply) => {
                            if let Some(session_gen) = core.active_authorized_session_gen() {
                                let backend = core.clipboard_sync.backend_arc();
                                let read_tx = clipboard_read_tx.clone();
                                let write_epoch = clipboard_write_epoch;
                                tokio::task::spawn_blocking(move || {
                                    let result = backend.read_candidates();
                                    let _ = read_tx.blocking_send(ClipboardReadCompleted {
                                        session_gen,
                                        write_epoch,
                                        result,
                                        reply: Some(reply),
                                    });
                                });
                            } else {
                                let _ = reply.send(Ok(false));
                            }
                        }
                        RuntimeControlCommand::TriggerDownlinkAudioCapture { pcm, reply } => {
                            core.audio_bridge.inject_test_downlink_pcm(pcm, reply);
                        }
                        RuntimeControlCommand::EvaluateAbrSample { sample, reply } => {
                            let decision = core.evaluate_abr_with_sample(sample);
                            let _ = reply.send(decision);
                        }
                        RuntimeControlCommand::QueryDesktopWorkerBitrates(reply) => {
                            let _ = reply.send(core.active_desktop_worker_bitrates_kbps());
                        }
                        RuntimeControlCommand::EmitAutoRatePanelNow => {
                            core.emit_auto_rate_panel_now();
                        }
                        RuntimeControlCommand::PublishSnapshotNow(reply) => {
                            core.publish_state_snapshot();
                            let _ = reply.send(core.build_current_state_view().revision);
                        }
                        RuntimeControlCommand::PublishTrackingTelemetryNow => {
                            core.push_tracking_telemetry();
                        }
                        RuntimeControlCommand::ExitVrStreamingToDesktop(reply) => {
                            let res = core.exit_vr_streaming_to_desktop();
                            let _ = reply.send(res);
                        }
                        RuntimeControlCommand::Shutdown => {
                            break;
                        }
                    }
                }
            }
        }

        if let Some(cancel_tx) = active_dial_cancel.take() {
            let _ = cancel_tx.send(());
        }
        graceful_shutdown_core_transport(&mut core).await;
        let _ = render_shutdown_tx.send(());
        if let Some(h) = mdns_handle {
            h.shutdown();
        }
        for h in aux_tasks {
            h.abort();
        }
        if shutdown_by_gui_command {
            let _ = core.gui_supervisor.is_running();
        } else {
            core.gui_supervisor.terminate_and_reap().await;
        }
        drop(core);
        let _ = RuntimePaths::remove_stale_socket(&runtime_paths_for_cleanup.gui_socket());
        for sock in &openxr_sockets_for_cleanup {
            let _ = RuntimePaths::remove_stale_socket(sock);
        }
        drop(openxr_state_lock_guard);
        let _ = stopped_tx.send(true);
    });

    Ok(AgentRuntimeHandle {
        runtime_paths: config.runtime_paths,
        openxr_state_socket,
        main_tcp_addr,
        manual_probe_addr,
        advertise_ipv4,
        service_id,
        state_rx,
        control_tx,
        media_gate,
        shm_writer,
        stopped_rx,
        loop_handle,
    })
}

fn same_socket_location(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (a.parent(), b.parent(), a.file_name(), b.file_name()) {
        (Some(pa), Some(pb), Some(fa), Some(fb)) if fa == fb => matches!(
            (std::fs::canonicalize(pa), std::fs::canonicalize(pb)),
            (Ok(ca), Ok(cb)) if ca == cb
        ),
        _ => false,
    }
}

/// 优雅停服收尾顺序：
/// 1) 停止无线推流并入队断开报文、取出底层传输句柄；
/// 2) 等待退休推流工作线程彻底退出并释放其持有的 `outbound_tx` 克隆；
/// 3) 闭合主 `outbound_tx` 并等待写任务自然刷出尾包与半关闭 TCP 写端；
/// 4) 执行其余幂等停服清理并再次兜底等待退休工作线程。
async fn graceful_shutdown_core_transport(core: &mut DaemonCore) {
    let transport = core.prepare_shutdown_disconnect();
    core.drain_retiring_workers().await;
    if let Some(transport) = transport {
        transport.flush_and_close(Duration::from_millis(100)).await;
    }
    core.cleanup_for_shutdown();
    core.drain_retiring_workers().await;
}

const DEFAULT_SYNC_FD_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// 等待内核 `sync_file`（或测试注入的 `eventfd`/管道）变为可读就绪（`POLLIN`），
/// 确保客户端 GPU 队列完成对 Swapchain 图像的写入后再释放槽位。
fn wait_sync_fd_readable(sync_fd: &OwnedFd, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: sync_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` 指向栈上有效 `pollfd`，`sync_fd` 在调用期间有效。
        let rc = unsafe { libc::poll(&raw mut pfd, 1, rem_ms) };
        if rc > 0 {
            return true;
        }
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        return false;
    }
}

fn spawn_default_openxr_frame_drainer(
    mut drain_rx: mpsc::Receiver<SubmittedOpenXrFrame>,
    control_tx: mpsc::Sender<RuntimeControlCommand>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut in_flight = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                maybe_frame = drain_rx.recv() => {
                    let Some(frame) = maybe_frame else {
                        break;
                    };
                    let tx = control_tx.clone();
                    in_flight.spawn(async move {
                        let SubmittedOpenXrFrame {
                            session_id,
                            in_flight_slots,
                            sync_fd,
                            ..
                        } = frame;
                        if let Some(fd) = sync_fd {
                            let ready = tokio::task::spawn_blocking(move || {
                                let ok = wait_sync_fd_readable(&fd, DEFAULT_SYNC_FD_WAIT_TIMEOUT);
                                drop(fd);
                                ok
                            })
                            .await
                            .unwrap_or(false);
                            if !ready {
                                tracing::warn!(
                                    session_id,
                                    "default OpenXR frame drainer timed out waiting for sync_fd; releasing slot to avoid deadlock"
                                );
                            }
                        }
                        for (swapchain_id, slot_index) in in_flight_slots {
                            let (reply_tx, reply_rx) = oneshot::channel();
                            if tx
                                .send(RuntimeControlCommand::CompleteOpenXrConsume {
                                    session_id,
                                    swapchain_id,
                                    slot_index,
                                    reply: reply_tx,
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                            let _ = reply_rx.await;
                        }
                    });
                }
                Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {}
            }
        }
        in_flight.abort_all();
        while in_flight.join_next().await.is_some() {}
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use bytes::BytesMut;
    use pico_ipc::shm::TrackingShmWriter;
    use pico_protocol::ch1::{Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event};
    use pico_protocol::frame::try_decode_mux_frame;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::connection_slot::{AuthorizedSession, ConnectionSlot};
    use crate::protocol_session::{TransportInboundEvent, attach_tcp_stream};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graceful_shutdown_drains_retiring_worker_before_flushing_and_closing_tcp() {
        let shm_writer = Arc::new(
            TrackingShmWriter::create(&format!(
                "pico-runtime-shutdown-test-{}",
                std::process::id()
            ))
            .expect("create test tracking shm"),
        );
        let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local test tcp listener");
        let addr = listener.local_addr().expect("listener local addr");

        let client_fut = TcpStream::connect(addr);
        let accept_fut = listener.accept();
        let (client_res, accept_res) = tokio::join!(client_fut, accept_fut);
        let mut peer_stream = client_res.expect("connect test tcp client");
        let (server_stream, peer_addr) = accept_res.expect("accept test tcp server");

        let conn_id = core.allocate_conn_id();
        let (inbound_tx, _inbound_rx) = mpsc::channel::<TransportInboundEvent>(16);
        let transport = attach_tcp_stream(
            conn_id,
            server_stream,
            peer_addr,
            [0x11; 8],
            false,
            Duration::from_secs(60),
            inbound_tx,
        );
        let worker_outbound_tx = transport
            .clone_media_sender()
            .expect("active transport should expose media_tx clone");

        core.attach_new_transport(transport);
        core.channel_table
            .register_switch_control(1, &[2])
            .expect("register ch1 switch control");
        let grant = core.media_gate.grant();
        let session = AuthorizedSession::new(
            "Test HMD".to_owned(),
            peer_addr.ip().to_string(),
            grant,
            Arc::clone(&shm_writer),
        );
        core.replace_connection(ConnectionSlot::Authorized { conn_id, session });

        // 模拟退休推流线程在 150ms（大于 flush_and_close 的 100ms 超时）后才退出并释放 outbound_tx 克隆；
        // 若停服顺序错误地先调用 flush_and_close(100ms)，writer_task 会在 ~100ms 被强行 abort（此时 worker 仍未退出）。
        let worker_exited = Arc::new(AtomicBool::new(false));
        let worker_exited_bg = Arc::clone(&worker_exited);
        let worker_handle = std::thread::Builder::new()
            .name("test-retiring-stream-worker".to_owned())
            .spawn(move || {
                let _held_outbound_tx = worker_outbound_tx;
                std::thread::sleep(Duration::from_millis(150));
                worker_exited_bg.store(true, Ordering::Release);
            })
            .expect("spawn retiring worker thread");
        core.push_retiring_worker_for_test(worker_handle);

        let worker_exited_reader = Arc::clone(&worker_exited);
        let peer_reader = tokio::spawn(async move {
            let mut raw = Vec::new();
            peer_stream
                .read_to_end(&mut raw)
                .await
                .expect("peer should read tail frames and clean TCP EOF");
            let saw_worker_exited_at_eof = worker_exited_reader.load(Ordering::Acquire);
            (raw, saw_worker_exited_at_eof)
        });

        graceful_shutdown_core_transport(&mut core).await;

        let (raw_bytes, saw_worker_exited_at_eof) =
            tokio::time::timeout(Duration::from_secs(3), peer_reader)
                .await
                .expect("peer should observe clean TCP EOF without hanging")
                .expect("peer reader task panicked");

        assert!(
            saw_worker_exited_at_eof,
            "graceful shutdown must wait for retiring workers to drop outbound_tx clones before flush_and_close closes TCP"
        );
        assert!(
            !raw_bytes.is_empty(),
            "peer must receive queued disconnect tail packet before TCP EOF"
        );

        let mut buf = BytesMut::from(raw_bytes.as_slice());
        let mut saw_disconnect_event = false;
        while let Some(mux) = try_decode_mux_frame(&mut buf).expect("decode tail mux frame") {
            if mux.channel == 1
                && let Ok(Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_))) =
                    decode_ch1_event(&mux.payload)
            {
                saw_disconnect_event = true;
            }
        }
        assert!(
            buf.is_empty(),
            "tail TCP stream must contain complete mux frames"
        );
        assert!(
            saw_disconnect_event,
            "peer must receive complete DisconnectRequest tail packet before clean EOF"
        );
    }

    #[derive(Debug)]
    struct NullTestAudioBackend;
    impl crate::audio::AudioIoBackend for NullTestAudioBackend {
        fn is_available(&self) -> bool {
            false
        }
        fn stop_streams(&mut self) {}
    }

    #[derive(Debug)]
    struct NullTestClipboardBackend;
    impl crate::clipboard::ClipboardBackend for NullTestClipboardBackend {
        fn is_available(&self) -> bool {
            false
        }
        fn read_candidates(
            &self,
        ) -> Result<
            Vec<pico_protocol::clipboard::RawClipboardCandidate>,
            crate::clipboard::ClipboardError,
        > {
            Ok(Vec::new())
        }
        fn write_normalized(
            &self,
            _normalized: &pico_protocol::clipboard::NormalizedClipboard,
        ) -> Result<(), crate::clipboard::ClipboardError> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_manual_dial_timeout_and_cancellation_do_not_stall_daemon_core_event_loop() {
        use pico_ipc::control::{
            ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage,
            DiagnosticLogLevel, encode_control_frame, try_decode_control_frame,
        };
        use pico_ipc::version::IpcVersion;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixStream;

        let tmp = tempfile::tempdir().expect("create temp runtime dir");
        let runtime_paths = RuntimePaths::from_dir(tmp.path().join("run"));
        let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
        cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
        cfg.enable_udp_discovery = false;
        cfg.enable_mdns_discovery = false;
        cfg.enable_ksni_tray = false;
        cfg.enable_auto_virtual_display_probe = false;
        cfg.enable_host_input_capture = false;
        cfg.host_capabilities_override = Some(HostCapabilities::default());
        cfg.audio_backend = Some(Box::new(NullTestAudioBackend));
        cfg.clipboard_backend = Some(Box::new(NullTestClipboardBackend));
        cfg.shm_name = format!("pico-dial-nonblock-test-{}", std::process::id());
        cfg.dial_timeout = Duration::from_millis(220);
        cfg.simulate_unresponsive_dial = true;

        let handle = start_agent_runtime(cfg)
            .await
            .expect("start isolated agent runtime");

        async fn connect_gui_client(sock: &std::path::Path) -> (UnixStream, BytesMut) {
            let mut stream = UnixStream::connect(sock).await.expect("connect gui.sock");
            let hs = encode_control_frame(&ControlClientMessage::Handshake(ControlHandshake {
                client_version: IpcVersion::CURRENT,
                initial_log_level: DiagnosticLogLevel::Warn,
            }))
            .unwrap();
            stream.write_all(&hs).await.unwrap();
            let mut buf = BytesMut::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = stream.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
                if let Some(msg) =
                    try_decode_control_frame::<ControlServerMessage>(&mut buf).unwrap()
                    && matches!(msg, ControlServerMessage::HandshakeAck(_))
                {
                    break;
                }
            }
            (stream, buf)
        }

        async fn read_response(
            stream: &mut UnixStream,
            buf: &mut BytesMut,
            expected_req_id: u64,
        ) -> Result<(), String> {
            let mut tmp = [0u8; 4096];
            loop {
                while let Some(msg) = try_decode_control_frame::<ControlServerMessage>(buf).unwrap()
                {
                    if let ControlServerMessage::Response { request_id, result } = msg
                        && request_id == expected_req_id
                    {
                        return result;
                    }
                }
                let n = stream.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            }
        }

        let (mut gui1, mut buf1) = connect_gui_client(&runtime_paths.gui_socket()).await;
        let (mut gui2, mut buf2) = connect_gui_client(&runtime_paths.gui_socket()).await;

        // 1) 发起对无响应端点 (:1) 的手动拨号（耗时 ~220ms）；验证拨号在途期间 `DaemonCore` 主循环与第二个 GUI 客户端毫秒级响应！
        let t0 = Instant::now();
        let req1 = encode_control_frame(&ControlClientMessage::Request {
            request_id: 101,
            command: ControlCommand::ConnectManualPeer {
                peer_ip: "127.0.0.1".to_owned(),
                peer_port: Some(1),
            },
        })
        .unwrap();
        gui1.write_all(&req1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let t_ping = Instant::now();
        let (snap_tx, snap_rx) = oneshot::channel();
        handle
            .control_tx
            .send(RuntimeControlCommand::PublishSnapshotNow(snap_tx))
            .await
            .unwrap();
        let _rev = tokio::time::timeout(Duration::from_millis(80), snap_rx)
            .await
            .expect("DaemonCore event loop must NOT stall while background dial is in flight")
            .unwrap();
        assert!(
            t_ping.elapsed() < Duration::from_millis(80),
            "control command took {:?} while dial was in flight",
            t_ping.elapsed()
        );

        // 第二个 GUI 客户端在拨号在途期间发送 SetLogLevel 请求同样立即返回成功。
        let req_fast = encode_control_frame(&ControlClientMessage::Request {
            request_id: 202,
            command: ControlCommand::SetLogLevel {
                min_level: DiagnosticLogLevel::Info,
            },
        })
        .unwrap();
        gui2.write_all(&req_fast).await.unwrap();
        let fast_res = tokio::time::timeout(
            Duration::from_millis(80),
            read_response(&mut gui2, &mut buf2, 202),
        )
        .await
        .expect("second GUI client must receive response while dial 1 is still pending");
        assert!(fast_res.is_ok());

        // 拨号 1 在 ~220ms 超时后干净返回 TimedOut 错误。
        let res1 = tokio::time::timeout(
            Duration::from_secs(2),
            read_response(&mut gui1, &mut buf1, 101),
        )
        .await
        .expect("dial 1 must complete after dial_timeout");
        let err1 = res1.expect_err("unresponsive dial must time out");
        assert!(
            err1.contains("timed out") || err1.contains("failed to connect"),
            "unexpected timeout error: {err1}"
        );
        assert!(t0.elapsed() >= Duration::from_millis(180));

        // 2) 再次发起无响应拨号 (:1)，随后立即由 gui2 发起指向真实监听端口的新拨号，验证旧拨号立即被取消、新拨号成功建连！
        let headset_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let headset_port = headset_listener.local_addr().unwrap().port();

        let req_stale = encode_control_frame(&ControlClientMessage::Request {
            request_id: 103,
            command: ControlCommand::ConnectManualPeer {
                peer_ip: "127.0.0.1".to_owned(),
                peer_port: Some(1),
            },
        })
        .unwrap();
        gui1.write_all(&req_stale).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let req_live = encode_control_frame(&ControlClientMessage::Request {
            request_id: 204,
            command: ControlCommand::ConnectManualPeer {
                peer_ip: "127.0.0.1".to_owned(),
                peer_port: Some(headset_port),
            },
        })
        .unwrap();
        gui2.write_all(&req_live).await.unwrap();

        let (cancelled_res, live_res, accepted_res) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(1),
                read_response(&mut gui1, &mut buf1, 103)
            ),
            tokio::time::timeout(
                Duration::from_secs(1),
                read_response(&mut gui2, &mut buf2, 204)
            ),
            tokio::time::timeout(Duration::from_secs(1), headset_listener.accept()),
        );
        let cancelled_err = cancelled_res
            .unwrap()
            .expect_err("superseded dial must return cancelled error");
        assert!(
            cancelled_err.contains("cancelled") || cancelled_err.contains("superseded"),
            "unexpected cancel message: {cancelled_err}"
        );
        live_res.unwrap().expect("newer live dial must succeed");
        let _accepted = accepted_res
            .unwrap()
            .expect("headset listener must accept newer dial");

        handle.shutdown().await;
    }
}
