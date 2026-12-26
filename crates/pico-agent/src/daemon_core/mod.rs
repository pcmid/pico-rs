mod abr_and_telemetry;
mod config_store;
mod control_ipc;
mod gui_supervisor;
mod openxr_server;
mod pch_and_input;
mod protocol_handlers;
pub(crate) mod session_state;
mod wireless_control;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::unix::io::AsFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use pico_ipc::control::{
    ActiveStreamingMode, DaemonStateView, DiagnosticLogEntry, DiagnosticLogLevel,
    DiscoveredHeadsetView, HostCapabilities,
};
use pico_ipc::shm::{TrackingShmReader, TrackingShmWriter};
use pico_ipc::time::WallUnixMs;
use pico_protocol::ch1::{AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, encode_ch1_mux_frame};
use pico_protocol::messages::{
    MouseCursorStyle, RpcResult, SteamVrState, UpdateGameEnvStateEvent, UpdateSteamVrStateEvent,
};
use tokio::sync::{mpsc, oneshot, watch};

pub use self::config_store::HostConfigStore;
pub use self::gui_supervisor::{GuiLaunchSpec, GuiSupervisor, resolve_gui_binary_with};
pub use self::openxr_server::OpenXrRegistry;

use crate::audio::{AudioBridge, PipeWireAudioBackend};
use crate::capabilities::PhysicalDisplayInfo;
use crate::channel_table::ChannelTable;
use crate::clipboard::{ClipboardSyncController, WaylandClipboardBackend};
use crate::connection_slot::{
    AuthorizedSession, ConnId, ConnectionSlot, PhysicalStreamResize, VirtualDisplayCleanup,
};
use crate::cursor_style::CursorStyleClassifier;
use crate::desktop_capture::DesktopCaptureConfig;
use crate::desktop_input::DesktopInputInjector;
use crate::discovery::generate_local_service_id;
use crate::gpu_vulkan::VulkanGpuContext;
use crate::gui_ipc::{GuiClientDiagSink, GuiCommandReply};
use crate::host_input_capture::{
    HostCaptureDeactivateReason, HostInputCapture, HostInputCaptureTier, SharedCursorPosition,
};
use crate::media_gate::MediaSessionGate;
use crate::openxr_ipc::{FrameConsumeMode, SubmittedOpenXrFrame, SwapchainAllocMode};
use crate::openxr_runtime::OpenXrRuntimeSwitcher;
use crate::protocol_session::{
    ActiveTransportHandle, ClockSyncTracker, DEFAULT_SESSION_INBOUND_TIMEOUT,
};
use crate::tray::{KsniTrayBackend, TrayController, TrayMenuSnapshot};
use crate::udp_probe::UdpProbeStatsUpdate;
use crate::video_encoder::VideoCodecProfile;
use crate::virtual_display::{
    ManagedVirtualDisplay, VirtualDisplayError, VirtualDisplayManager, VirtualOutputProvider,
};
use crate::wireless_stream::{
    CompletedOpenXrConsume, DesktopFrameProviderFactory, VrStereoEncodeConfig,
    WirelessStreamTelemetryUpdate, resolve_supported_codec_profile_for_host,
};

pub const DEFAULT_WIRELESS_CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_PCH_HANDOVER_TIMEOUT: Duration = Duration::from_secs(2);
/// Post-exit edge re-entry cooldown absorbing inertia after leaving State B (`PCHActive`).
pub const DEFAULT_PCH_EXIT_COOLDOWN: Duration = Duration::from_millis(400);
/// Maximum bounded FIFO queue capacity for mouse events captured during a PC-initiated
/// `PCHRequestEvent::enter -> PCHActiveEvent(true)` handshake round-trip (zero dropped frames).
pub const MAX_PCH_HANDOVER_QUEUE_LEN: usize = 256;
pub const DEFAULT_DISPLAY_PERIOD_NS: i64 = 11_111_111; // 90Hz
/// 最近位姿帧失活窗口：超过 1 秒无新位姿更新时 `tracking_hz` 上报 `0.0`。
pub const TRACKING_POSE_STALE_WINDOW_NS: i64 = 1_000_000_000;
/// 最近推流帧失活窗口：超过 1 秒无新帧推送时 `push_fps` 与 `push_bitrate_kbps` 归零。
pub const STREAM_PUSH_STALE_WINDOW: Duration = Duration::from_secs(1);

/// Desktop cursor style update emitted asynchronously from capture backends to `DaemonCore`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopCursorStyleUpdate {
    pub session_gen: u64,
    pub display_id: String,
    pub style: MouseCursorStyle,
}

/// Result of an asynchronous non-blocking virtual display create/resize operation executed off the
/// `DaemonCore` event loop.
#[derive(Debug)]
pub enum VirtualDisplayAsyncCompleted {
    Created {
        session_gen: u64,
        request_id: String,
        slot_display_id: String,
        result: Result<ManagedVirtualDisplay, VirtualDisplayError>,
    },
    Resized {
        session_gen: u64,
        request_id: String,
        display_id: String,
        prev_width: u32,
        prev_height: u32,
        result: Result<ManagedVirtualDisplay, VirtualDisplayError>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WirelessConfirmTimeoutEvent {
    pub conn_id: ConnId,
    pub request_token: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreSecurityStats {
    pub dropped_unregistered_frames: u64,
    pub blocked_unauth_ch1_events: u64,
    pub ignored_peer_connect_fields: u64,
    pub prc1_reconnects: u64,
}

/// 当 GUI 发送 `ControlCommand::ConnectManualPeer` 时交由异步事件循环执行拨号的挂起请求。
pub struct PendingManualDial {
    pub target: SocketAddr,
    pub reply: oneshot::Sender<GuiCommandReply>,
}

/// `DaemonCore::handle_gui_event` 返回的异步事件循环后置动作。
pub enum GuiEventAction {
    None,
    ManualDial(PendingManualDial),
    /// 已受理 `ControlCommand::ShutdownAgent`，等待该响应帧刷新到 `gui.sock` 后退出事件循环。
    ShutdownAfterReply(oneshot::Receiver<()>),
}

/// 单异步任务独占持有、内部彻底零 `Mutex` 的后台状态中枢。
///
/// 会话级状态（无线推流工作线程与协商轨道、PCH 运行态、90Hz 追踪摄取器、多屏光标样式追踪器、
/// 虚拟屏在途异步状态与待落盘远端剪贴板队列）全部内聚于 `ConnectionSlot::Authorized(AuthorizedSession)`，
/// 随连接状态机切换自动释放清理。
pub struct DaemonCore {
    pub service_id: String,
    pub config_store: HostConfigStore,
    pub connection: ConnectionSlot,
    pub channel_table: ChannelTable,
    pub openxr_registry: OpenXrRegistry,
    pub gui_supervisor: GuiSupervisor,
    pub host_capabilities: HostCapabilities,
    pub host_gpu_name: Option<String>,
    pub media_gate: Arc<MediaSessionGate>,
    pub shm_writer: Arc<TrackingShmWriter>,
    pub openxr_switcher: OpenXrRuntimeSwitcher,
    pub clipboard_sync: ClipboardSyncController,
    pub audio_bridge: AudioBridge,
    pub tray_controller: TrayController,
    pub clock_sync: ClockSyncTracker,
    pub swapchain_alloc_mode: SwapchainAllocMode,
    pub frame_consume_mode: FrameConsumeMode,
    pub wireless_confirm_timeout: Duration,
    pub(super) session_inbound_timeout: Duration,
    pub(super) last_inbound_activity_at: Option<Instant>,
    pub security_stats: CoreSecurityStats,

    pub(super) shm_reader: Option<TrackingShmReader>,
    pub(super) openxr_runtime_last_error: Option<String>,
    pub(super) discovered_headsets: BTreeMap<String, DiscoveredHeadsetView>,
    pub(super) gui_clients: BTreeMap<u64, GuiClientDiagSink>,
    pub(super) active_transport: Option<ActiveTransportHandle>,
    pub(super) vdisp_cleanup: Option<Arc<dyn VirtualDisplayCleanup>>,
    pub(super) virtual_display_manager: Arc<VirtualDisplayManager>,
    pub(super) vdisp_op_tx: Option<mpsc::Sender<VirtualDisplayAsyncCompleted>>,
    pub(super) auto_virtual_display_probe: bool,
    pub(super) virtual_display_provider_explicit: bool,
    pub(super) confirm_timeout_tx: Option<mpsc::Sender<WirelessConfirmTimeoutEvent>>,
    pub(super) state_tx: watch::Sender<Arc<DaemonStateView>>,
    pub(super) revision: u64,
    pub(super) next_conn_id: u64,
    pub(super) next_confirm_token: u64,
    pub(super) display_period_ns: i64,
    pub(super) last_prc1_token: Option<[u8; 8]>,
    pub(super) async_clipboard_io: bool,
    pub(super) vulkan_contexts: BTreeMap<[u8; 16], Arc<VulkanGpuContext>>,
    pub(super) openxr_frame_tx: Option<mpsc::Sender<SubmittedOpenXrFrame>>,
    pub(super) physical_stream_resize_tx: Option<mpsc::Sender<PhysicalStreamResize>>,
    pub(super) physical_displays_override: Option<Vec<PhysicalDisplayInfo>>,
    pub(super) vr_encode_config: VrStereoEncodeConfig,
    pub(super) vr_resolved_codec: VideoCodecProfile,
    pub(super) vr_worker_rejected_frames: u64,
    pub(super) retiring_worker_tx: mpsc::UnboundedSender<std::thread::JoinHandle<()>>,
    pub(super) retiring_worker_rx: mpsc::UnboundedReceiver<std::thread::JoinHandle<()>>,
    pub(super) retiring_workers: Vec<std::thread::JoinHandle<()>>,
    pub(super) desktop_input: DesktopInputInjector,
    pub(super) host_input_capture: Option<HostInputCapture>,
    pub(super) host_cursor_position: SharedCursorPosition,
    pub(super) host_input_capture_tier: Option<HostInputCaptureTier>,
    pub(super) host_input_capture_backend_name: Option<String>,
    pub(super) pch_handover_timeout: Duration,
    pub(super) desktop_frame_provider_factory: Option<DesktopFrameProviderFactory>,
    pub(super) desktop_capture_config: DesktopCaptureConfig,
    pub(super) udp_probe_stats_tx: Option<mpsc::Sender<UdpProbeStatsUpdate>>,
    pub(super) stream_telemetry_tx: Option<mpsc::Sender<WirelessStreamTelemetryUpdate>>,
    pub(super) vr_complete_tx: Option<mpsc::Sender<CompletedOpenXrConsume>>,
    pub(super) cursor_style_tx: Option<mpsc::Sender<DesktopCursorStyleUpdate>>,
    pub(super) cursor_classifier: Option<Arc<CursorStyleClassifier>>,
    pub(super) pending_openxr_session_exit_deadline: Option<Instant>,
}

impl DaemonCore {
    pub fn new(
        shm_writer: Arc<TrackingShmWriter>,
    ) -> (Self, watch::Receiver<Arc<DaemonStateView>>) {
        let initial_view = Arc::new(DaemonStateView::default());
        let (state_tx, state_rx) = watch::channel(Arc::clone(&initial_view));
        let media_gate = Arc::new(MediaSessionGate::new());
        let clipboard_sync = ClipboardSyncController::new(
            Box::new(WaylandClipboardBackend),
            Arc::clone(&media_gate),
        );
        let audio_bridge = AudioBridge::new(
            Box::new(PipeWireAudioBackend::new(Arc::clone(&media_gate))),
            Arc::clone(&media_gate),
        );
        let tray_controller = TrayController::new(
            Box::new(KsniTrayBackend::degraded(TrayMenuSnapshot::from_state(
                &initial_view,
            ))),
            &initial_view,
        );
        let shm_reader = shm_writer
            .export_readonly_fd()
            .ok()
            .and_then(|fd| TrackingShmReader::from_readonly_fd(fd.as_fd()).ok());
        let vr_encode_config = VrStereoEncodeConfig::default();
        let (retiring_worker_tx, retiring_worker_rx) = mpsc::unbounded_channel();

        let mut core = Self {
            service_id: generate_local_service_id(),
            config_store: HostConfigStore::default(),
            connection: ConnectionSlot::Disconnected,
            channel_table: ChannelTable::new_tcp_initial(),
            openxr_registry: OpenXrRegistry::default(),
            gui_supervisor: GuiSupervisor::default(),
            host_capabilities: HostCapabilities::default(),
            host_gpu_name: None,
            media_gate,
            shm_writer,
            openxr_switcher: OpenXrRuntimeSwitcher::default_from_env(),
            clipboard_sync,
            audio_bridge,
            tray_controller,
            clock_sync: ClockSyncTracker::new(),
            swapchain_alloc_mode: SwapchainAllocMode::default(),
            frame_consume_mode: FrameConsumeMode::Immediate,
            wireless_confirm_timeout: DEFAULT_WIRELESS_CONFIRM_TIMEOUT,
            session_inbound_timeout: DEFAULT_SESSION_INBOUND_TIMEOUT,
            last_inbound_activity_at: None,
            security_stats: CoreSecurityStats::default(),
            shm_reader,
            openxr_runtime_last_error: None,
            discovered_headsets: BTreeMap::new(),
            gui_clients: BTreeMap::new(),
            active_transport: None,
            vdisp_cleanup: None,
            virtual_display_manager: Arc::new(VirtualDisplayManager::unavailable()),
            vdisp_op_tx: None,
            auto_virtual_display_probe: false,
            virtual_display_provider_explicit: false,
            confirm_timeout_tx: None,
            state_tx,
            revision: 0,
            next_conn_id: 0,
            next_confirm_token: 0,
            display_period_ns: DEFAULT_DISPLAY_PERIOD_NS,
            last_prc1_token: None,
            async_clipboard_io: false,
            vulkan_contexts: BTreeMap::new(),
            openxr_frame_tx: None,
            physical_stream_resize_tx: None,
            physical_displays_override: None,
            vr_encode_config,
            vr_resolved_codec: vr_encode_config.preferred_codec,
            vr_worker_rejected_frames: 0,
            retiring_worker_tx,
            retiring_worker_rx,
            retiring_workers: Vec::new(),
            desktop_input: DesktopInputInjector::new_lazy(),
            host_input_capture: None,
            host_cursor_position: SharedCursorPosition::new(),
            host_input_capture_tier: None,
            host_input_capture_backend_name: None,
            pch_handover_timeout: DEFAULT_PCH_HANDOVER_TIMEOUT,
            desktop_frame_provider_factory: None,
            desktop_capture_config: DesktopCaptureConfig::default(),
            udp_probe_stats_tx: None,
            stream_telemetry_tx: None,
            vr_complete_tx: None,
            cursor_style_tx: None,
            cursor_classifier: None,
            pending_openxr_session_exit_deadline: None,
        };
        core.sync_vr_encode_config_from_streaming();
        core.audio_bridge.update_policy_with_volume(
            core.config_store.streaming.audio_output,
            core.config_store.streaming.audio_mic_enabled,
            core.config_store.streaming.audio_mic_volume_pct,
        );
        core.publish_state_snapshot();
        (core, state_rx)
    }

    pub(super) fn authorized_session(&self) -> Option<&AuthorizedSession> {
        match &self.connection {
            ConnectionSlot::Authorized { session, .. } => Some(session),
            _ => None,
        }
    }

    pub(super) fn authorized_session_mut(&mut self) -> Option<&mut AuthorizedSession> {
        match &mut self.connection {
            ConnectionSlot::Authorized { session, .. } => Some(session),
            _ => None,
        }
    }

    pub fn set_confirm_timeout_tx(&mut self, tx: mpsc::Sender<WirelessConfirmTimeoutEvent>) {
        self.confirm_timeout_tx = Some(tx);
    }

    pub fn set_session_inbound_timeout(&mut self, timeout: Duration) {
        self.session_inbound_timeout = timeout;
    }

    pub const fn session_inbound_timeout(&self) -> Duration {
        self.session_inbound_timeout
    }

    pub fn set_pch_handover_timeout(&mut self, timeout: Duration) {
        self.pch_handover_timeout = timeout;
    }

    pub const fn pch_handover_timeout(&self) -> Duration {
        self.pch_handover_timeout
    }

    pub fn host_cursor_position_handle(&self) -> SharedCursorPosition {
        self.host_cursor_position.clone()
    }

    pub fn set_virtual_display_cleanup(&mut self, cleanup: Option<Arc<dyn VirtualDisplayCleanup>>) {
        self.vdisp_cleanup = cleanup;
    }

    pub fn set_virtual_display_manager(&mut self, manager: Arc<VirtualDisplayManager>) {
        self.virtual_display_manager = manager;
        self.virtual_display_provider_explicit = true;
    }

    pub fn set_virtual_display_provider(
        &mut self,
        provider: Option<Arc<dyn VirtualOutputProvider>>,
    ) {
        match provider {
            Some(p) => {
                self.virtual_display_manager = Arc::new(VirtualDisplayManager::with_provider(p));
                self.virtual_display_provider_explicit = true;
            }
            None => {
                self.virtual_display_manager = Arc::new(VirtualDisplayManager::unavailable());
                self.virtual_display_provider_explicit = false;
            }
        }
    }

    pub fn set_auto_virtual_display_probe(&mut self, enabled: bool) {
        self.auto_virtual_display_probe = enabled;
    }

    pub fn refresh_auto_virtual_display_manager(&mut self) {
        if self.auto_virtual_display_probe && !self.virtual_display_provider_explicit {
            self.virtual_display_manager =
                Arc::new(VirtualDisplayManager::detect_auto(&self.host_capabilities));
        }
    }

    pub fn set_vdisp_op_tx(&mut self, tx: mpsc::Sender<VirtualDisplayAsyncCompleted>) {
        self.vdisp_op_tx = Some(tx);
    }

    pub fn virtual_display_manager(&self) -> &Arc<VirtualDisplayManager> {
        &self.virtual_display_manager
    }

    pub fn set_openxr_frame_tx(&mut self, tx: Option<mpsc::Sender<SubmittedOpenXrFrame>>) {
        self.openxr_frame_tx = tx;
    }

    pub fn set_physical_stream_resize_tx(
        &mut self,
        tx: Option<mpsc::Sender<PhysicalStreamResize>>,
    ) {
        self.physical_stream_resize_tx = tx;
    }

    pub fn set_physical_displays_override(&mut self, displays: Option<Vec<PhysicalDisplayInfo>>) {
        self.physical_displays_override = displays;
    }

    pub fn set_desktop_input_injector(&mut self, injector: DesktopInputInjector) {
        self.desktop_input = injector;
    }

    pub fn set_host_input_capture(&mut self, capture: Option<HostInputCapture>) {
        if let Some(mut prev) = self.host_input_capture.take() {
            prev.shutdown();
        }
        self.clear_pch_runtime_flags();
        self.host_input_capture_tier = None;
        self.host_input_capture_backend_name = None;
        if let Some(session) = self.authorized_session_mut() {
            session.pch.exit_cooldown_until = None;
            session.pch.last_screen_id = None;
            session.pch.auto_entered = false;
            session.pch.pending_deactivate_notify = None;
        }
        if let Some(ref cap) = capture {
            self.host_cursor_position = cap.cursor_position_handle();
        } else {
            self.host_cursor_position = SharedCursorPosition::new();
        }
        self.host_input_capture = capture;
        self.sync_desktop_input_displays();
        self.sync_host_input_capture_config();
    }

    pub fn set_vr_encode_config(&mut self, cfg: VrStereoEncodeConfig) {
        self.vr_encode_config = cfg;
        self.vr_resolved_codec = cfg.preferred_codec;
    }

    pub const fn current_vr_encode_config(&self) -> VrStereoEncodeConfig {
        self.vr_encode_config
    }

    pub const fn current_vr_resolved_codec(&self) -> VideoCodecProfile {
        self.vr_resolved_codec
    }

    pub const fn vr_worker_rejected_frames(&self) -> u64 {
        self.vr_worker_rejected_frames
    }

    /// 按当前 `config_store.streaming` 中的 VR 游戏显示配置与 Vulkan Video 真实编码能力同步更新 `VrStereoEncodeConfig`。
    pub fn sync_vr_encode_config_from_streaming(&mut self) {
        let prev = self.vr_encode_config;
        let updated = VrStereoEncodeConfig::from_streaming_settings(
            &self.config_store.streaming,
            prev.scaling_mode,
            prev.refresh_rate,
        );
        self.vr_encode_config = updated;
        let gpu_ctx = self.vulkan_contexts.values().next().map(Arc::as_ref);
        let vk_codecs = &self.host_capabilities.video_and_memory.supported_codecs;
        self.vr_resolved_codec =
            resolve_supported_codec_profile_for_host(gpu_ctx, vk_codecs, updated.preferred_codec);
    }

    pub fn set_desktop_frame_provider_factory(
        &mut self,
        factory: Option<DesktopFrameProviderFactory>,
    ) {
        self.desktop_frame_provider_factory = factory;
    }

    pub fn set_desktop_capture_config(&mut self, cfg: DesktopCaptureConfig) {
        self.desktop_capture_config = cfg;
    }

    pub fn set_wireless_runtime_channels(
        &mut self,
        udp_probe_stats_tx: mpsc::Sender<UdpProbeStatsUpdate>,
        stream_telemetry_tx: mpsc::Sender<WirelessStreamTelemetryUpdate>,
        vr_complete_tx: mpsc::Sender<CompletedOpenXrConsume>,
    ) {
        self.udp_probe_stats_tx = Some(udp_probe_stats_tx);
        self.stream_telemetry_tx = Some(stream_telemetry_tx);
        self.vr_complete_tx = Some(vr_complete_tx);
    }

    pub fn set_cursor_style_tx(&mut self, tx: mpsc::Sender<DesktopCursorStyleUpdate>) {
        self.cursor_style_tx = Some(tx);
    }

    /// 启用异步剪贴板 I/O 模式：收到远端 `ClipboardUpdateEvent` 后仅校验登记防回环，将阻塞写入交由运行时后台线程执行。
    pub fn enable_async_clipboard_io(&mut self) {
        self.async_clipboard_io = true;
    }

    pub fn take_pending_remote_clipboard_writes(
        &mut self,
    ) -> Vec<(u64, pico_protocol::clipboard::NormalizedClipboard)> {
        let Some(session) = self.authorized_session_mut() else {
            return Vec::new();
        };
        let session_gen = session.media_generation();
        session
            .pending_remote_clipboard_writes
            .drain(..)
            .map(|norm| (session_gen, norm))
            .collect()
    }

    pub fn active_authorized_session_gen(&self) -> Option<u64> {
        self.authorized_session()
            .map(AuthorizedSession::media_generation)
    }

    pub fn active_clipboard_poll_session_gen(&self) -> Option<u64> {
        if !self.config_store.streaming.desktop_clipboard || !self.clipboard_sync.is_enabled() {
            return None;
        }
        self.active_authorized_session_gen()
    }

    pub fn is_vr_game_env_ready(&self) -> bool {
        !self
            .host_capabilities
            .video_and_memory
            .supported_codecs
            .is_empty()
    }

    pub(super) fn effective_steamvr_state_for_query(&mut self) -> i32 {
        if !self.is_vr_game_env_ready() {
            return 0;
        }
        let has_openxr = self.openxr_registry.active_session_count() > 0;
        let Some(session) = self.authorized_session_mut() else {
            return 0;
        };
        if !session.km_reverse_control_only
            && session.wireless.steamvr_state == SteamVrState::Standby
            && has_openxr
        {
            session.wireless.steamvr_state = SteamVrState::Ready;
        }
        session.wireless.steamvr_state.as_i32()
    }

    pub(super) fn handle_vr_capability_change(&mut self, was_vr_ready: bool) {
        let now_vr_ready = self.is_vr_game_env_ready();
        if was_vr_ready != now_vr_ready {
            if !now_vr_ready
                && let Some(session) = self.authorized_session_mut()
                && session.wireless.active_mode != ActiveStreamingMode::VrStereo
            {
                session.wireless.steamvr_state = SteamVrState::Standby;
                session.wireless.hmd_launched_vr = false;
            }
            self.notify_authorized_game_env_and_steamvr_state();
        }
    }

    pub(super) fn notify_authorized_game_env_and_steamvr_state(&mut self) {
        if !matches!(self.connection, ConnectionSlot::Authorized { .. }) {
            return;
        }
        let vr_ready = self.is_vr_game_env_ready();
        let env_result = if vr_ready {
            RpcResult::success()
        } else {
            RpcResult::failed()
        };
        self.send_ch1_envelope(&Ch1EventEnvelope::PreAuth(
            PreAuthCh1Event::UpdateGameEnvState(UpdateGameEnvStateEvent {
                result: Some(env_result),
            }),
        ));
        let state = self.effective_steamvr_state_for_query();
        self.send_ch1_envelope(&Ch1EventEnvelope::Auth(AuthCh1Event::UpdateSteamVrState(
            UpdateSteamVrStateEvent {
                steamvr_state: state,
            },
        )));
    }

    pub fn set_host_capabilities(&mut self, caps: HostCapabilities) {
        let was_vr_ready = self.is_vr_game_env_ready();
        self.host_capabilities = caps;
        self.sync_vr_encode_config_from_streaming();
        self.handle_vr_capability_change(was_vr_ready);
        self.publish_state_snapshot();
    }

    pub fn set_host_gpu_name(&mut self, gpu_name: Option<String>) {
        self.host_gpu_name = gpu_name;
        self.publish_state_snapshot();
    }

    pub fn set_host_capabilities_and_gpu_name(
        &mut self,
        caps: HostCapabilities,
        gpu_name: Option<String>,
    ) {
        let was_vr_ready = self.is_vr_game_env_ready();
        self.host_capabilities = caps;
        if gpu_name.is_some() {
            self.host_gpu_name = gpu_name;
        }
        self.refresh_auto_virtual_display_manager();
        self.sync_vr_encode_config_from_streaming();
        self.handle_vr_capability_change(was_vr_ready);
        self.publish_state_snapshot();
    }

    pub fn set_manual_detect_endpoint(&mut self, endpoint: Option<String>) {
        self.config_store.manual_detect_endpoint = endpoint;
        self.publish_state_snapshot();
    }

    pub fn active_gui_client_count(&self) -> usize {
        self.gui_clients.len()
    }

    pub fn has_active_transport(&self) -> bool {
        self.active_transport.is_some()
    }

    pub fn current_tray_snapshot(&self) -> &TrayMenuSnapshot {
        self.tray_controller.current_snapshot()
    }

    pub fn allocate_conn_id(&mut self) -> ConnId {
        self.next_conn_id = self.next_conn_id.saturating_add(1);
        ConnId(self.next_conn_id)
    }

    pub fn next_confirm_token(&mut self) -> u64 {
        self.next_confirm_token = self.next_confirm_token.saturating_add(1);
        self.next_confirm_token
    }

    pub(super) fn collect_retiring_workers(&mut self) {
        while let Ok(handle) = self.retiring_worker_rx.try_recv() {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                self.retiring_workers.push(handle);
            }
        }
        let mut still_running = Vec::with_capacity(self.retiring_workers.len());
        for handle in std::mem::take(&mut self.retiring_workers) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                still_running.push(handle);
            }
        }
        self.retiring_workers = still_running;
    }

    /// 停服前等待所有已非阻塞退出的桌面/VR 编码工作线程彻底 join 完毕，防止悬空线程与资源竞争。
    pub async fn drain_retiring_workers(&mut self) {
        self.collect_retiring_workers();
        let handles = std::mem::take(&mut self.retiring_workers);
        for handle in handles {
            let join_task = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            });
            let _ = tokio::time::timeout(Duration::from_secs(5), join_task).await;
        }
    }

    #[cfg(test)]
    pub(crate) fn push_retiring_worker_for_test(&mut self, handle: std::thread::JoinHandle<()>) {
        self.retiring_workers.push(handle);
    }

    /// 唯一连接状态替换入口：
    /// - 离开 `Authorized` 时先静默解除宿主机 `evdev` 抓取与按键按压，再销毁旧 `AuthorizedSession`
    ///   （在 `Drop` 内先通知捕获/编码工作线程非阻塞退出、再销毁虚拟显示器并清零 `PICOTRK2` 与 `MediaSessionGate`），
    ///   最后统一复位宿主机音频、剪贴板、媒体通道绑定与链路/追踪/串流遥测；
    /// - 进入新 `Authorized` 时自动绑定退休线程收集端并同步显示器布局与输入抓取配置。
    pub fn replace_connection(&mut self, mut next_slot: ConnectionSlot) {
        self.pending_openxr_session_exit_deadline = None;
        let leaving_capture = self
            .authorized_session()
            .map(|s| s.pch.host_input_capture_active);
        if let ConnectionSlot::Authorized { session, .. } = &mut next_slot {
            session.set_retiring_worker_sink(Some(self.retiring_worker_tx.clone()));
        }

        if let Some(had_capture) = leaving_capture {
            self.host_cursor_position.clear();
            self.desktop_input.release_all_pressed();
            if let Some(capture) = &self.host_input_capture {
                capture.configure_edge_push(false);
                if had_capture {
                    capture.exit_pch(false, HostCaptureDeactivateReason::SessionEnded);
                }
            }
        }

        let prev_slot = std::mem::replace(&mut self.connection, next_slot);
        drop(prev_slot);
        self.collect_retiring_workers();

        if leaving_capture.is_some() {
            // 递增出站媒体队列世代，确保已排入 media_rx 的旧会话视频/音频/排空控制帧
            // 绝不会在后续切回 Ch1Idle 后发出的拆轨/断开报文之后倒灌写上同一条 TCP 连接。
            self.advance_transport_media_epoch();
            let keep_ch1 = matches!(
                self.connection,
                ConnectionSlot::Ch1Idle { .. }
                    | ConnectionSlot::AwaitingWirelessConfirm { .. }
                    | ConnectionSlot::Authorized { .. }
            );
            if keep_ch1 {
                self.channel_table.unbind_all_media_channels();
            } else {
                self.channel_table.reset();
            }
            self.clipboard_sync.reset_state();
            self.audio_bridge.stop_all();
            self.display_period_ns = DEFAULT_DISPLAY_PERIOD_NS;
            self.reset_link_and_tracking_telemetry();
            self.push_streaming_telemetry();
        } else if matches!(self.connection, ConnectionSlot::Disconnected) {
            self.host_cursor_position.clear();
            self.desktop_input.release_all_pressed();
            if let Some(capture) = &self.host_input_capture {
                capture.configure_edge_push(false);
            }
            self.audio_bridge.stop_all();
        }

        self.sync_desktop_input_displays();
        self.sync_host_input_capture_config();
        self.sync_audio_streaming_activation();
        self.publish_state_snapshot();
    }

    pub(in crate::daemon_core) fn current_transport_media_epoch(&self) -> u64 {
        self.active_transport
            .as_ref()
            .map_or(0, ActiveTransportHandle::current_media_epoch)
    }

    pub(in crate::daemon_core) fn advance_transport_media_epoch(&self) {
        if let Some(transport) = &self.active_transport {
            transport.advance_media_epoch();
        }
    }

    /// 重置时钟同步基线、SHM 链路遥测（RTT / 偏移）并向已连入 GUI 推送归零后的链路与追踪遥测。
    pub(super) fn reset_link_and_tracking_telemetry(&mut self) {
        self.clock_sync.clear();
        self.shm_writer
            .update_link_telemetry(0, 0, self.display_period_ns as u64);
        self.push_link_telemetry(0, 0);
        self.push_tracking_telemetry();
    }

    /// 判断当前连接是否处于已授权且存在活跃视频/媒体推流会话的状态。
    pub fn has_active_media_streaming(&self) -> bool {
        let Some(session) = self.authorized_session() else {
            return false;
        };
        self.media_gate
            .is_frame_authorized(session.media_generation())
            && session.has_active_video_stream()
    }
}

pub fn make_diag_log(
    level: DiagnosticLogLevel,
    target: impl Into<String>,
    message: impl Into<String>,
) -> DiagnosticLogEntry {
    DiagnosticLogEntry {
        timestamp: WallUnixMs::now(),
        level,
        target: target.into(),
        message: message.into(),
    }
}

pub fn encode_ch1_for_table(table: &ChannelTable, env: &Ch1EventEnvelope) -> Option<Bytes> {
    let ch = table.pico_connect_channel()?;
    encode_ch1_mux_frame(ch, env).ok()
}
