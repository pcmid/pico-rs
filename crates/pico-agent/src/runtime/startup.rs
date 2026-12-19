use std::sync::Arc;
use std::time::Duration;

use pico_ipc::control::HostCapabilities;
use pico_ipc::runtime_dir::SingleInstanceLock;
use pico_ipc::shm::TrackingShmWriter;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::config::{AgentRuntimeConfig, AgentRuntimeHandle, RuntimeControlCommand};
use super::control_and_shutdown::spawn_default_openxr_frame_drainer;
use super::event_loop::{EventLoopContext, spawn_event_loop};
use crate::audio::AudioBridge;
use crate::capabilities::probe_host_capabilities_and_gpu_name;
use crate::clipboard::ClipboardSyncController;
use crate::daemon_core::{
    DaemonCore, DesktopCursorStyleUpdate, GuiSupervisor, HostConfigStore,
    VirtualDisplayAsyncCompleted, WirelessConfirmTimeoutEvent,
};
use crate::desktop_input::DesktopInputInjector;
use crate::discovery::{
    DiscoveryEvent, MdnsDiscoveryConfig, MdnsServiceHandle, UdpDiscoveryConfig,
    detect_local_lan_ipv4, spawn_manual_probe_server, spawn_mdns_discovery, spawn_udp_discovery,
};
use crate::gui_ipc::{GuiServerEvent, spawn_gui_ipc_server};
use crate::host_input_capture::{HostInputCapture, new_split_host_input_event_channels};
use crate::openxr_ipc::{
    FrameConsumeMode, RenderServerEvent, SubmittedOpenXrFrame, spawn_openxr_ipc_servers,
};
use crate::protocol_session::TransportInboundEvent;
use crate::tray::{KsniTrayBackend, TrayAction, TrayController, TrayMenuSnapshot};
use crate::udp_probe::UdpProbeStatsUpdate;
use crate::wireless_stream::{
    CompletedOpenXrConsume, VrStereoEncodeConfig, WirelessStreamTelemetryUpdate,
};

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

    let (host_capture_sink, host_capture_crit_rx, host_capture_motion_rx, host_capture_motion_slot) =
        new_split_host_input_event_channels(4);
    if let Some(custom_capture) = config.host_input_capture_backend {
        match HostInputCapture::spawn_custom(custom_capture, Arc::new(host_capture_sink)) {
            Ok(capture) => core.set_host_input_capture(Some(capture)),
            Err(err) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    %err,
                    "failed to start injected custom host input capture backend"
                );
            }
        }
    } else if config.enable_host_input_capture {
        let cursor_pos = core.host_cursor_position_handle();
        match HostInputCapture::spawn_auto(Arc::new(host_capture_sink), cursor_pos) {
            Ok(capture) => core.set_host_input_capture(Some(capture)),
            Err(err) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    %err,
                    "failed to start Linux evdev host input capture worker"
                );
            }
        }
    }

    let (caps_probe_tx, caps_probe_rx) = mpsc::channel::<(HostCapabilities, Option<String>)>(1);
    let caps_probe_pending = if let Some(caps) = config.host_capabilities_override {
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

    let (discovery_tx, discovery_rx) = mpsc::channel::<DiscoveryEvent>(128);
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
    let (tray_action_tx, tray_action_rx) = mpsc::channel::<TrayAction>(32);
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
                    target: super::LOG_TARGET,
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
                tracing::warn!(
                    target: super::LOG_TARGET,
                    %err,
                    "mdns-sd _picoxrss2._tcp.local. failed to start; continuing in degraded mode"
                );
                None
            }
        }
    } else {
        None
    };

    // 4. 启动双 Socket IPC 服务端（gui.sock 与 openxr.sock）
    let (gui_tx, gui_rx) = mpsc::channel::<GuiServerEvent>(256);
    let gui_task =
        spawn_gui_ipc_server(&config.runtime_paths.gui_socket(), state_rx.clone(), gui_tx).await?;
    aux_tasks.push(gui_task);

    let (render_tx, render_rx) = mpsc::channel::<RenderServerEvent>(256);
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
                    target: super::LOG_TARGET,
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
                        target: super::LOG_TARGET,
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
                    target: super::LOG_TARGET,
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
    let (transport_tx, transport_rx) = mpsc::channel::<TransportInboundEvent>(512);
    let (confirm_timeout_tx, confirm_timeout_rx) = mpsc::channel::<WirelessConfirmTimeoutEvent>(32);
    let (control_tx, control_rx) = mpsc::channel::<RuntimeControlCommand>(256);
    core.set_confirm_timeout_tx(confirm_timeout_tx);
    core.clock_sync
        .set_steady_interval(config.clock_sync_steady_interval);
    let (udp_probe_stats_tx, udp_probe_stats_rx) = mpsc::channel::<UdpProbeStatsUpdate>(32);
    let (stream_telemetry_tx, stream_telemetry_rx) =
        mpsc::channel::<WirelessStreamTelemetryUpdate>(32);
    let (vr_complete_tx, vr_complete_rx) = mpsc::channel::<CompletedOpenXrConsume>(64);
    let (cursor_style_tx, cursor_style_rx) = mpsc::channel::<DesktopCursorStyleUpdate>(64);
    let (vdisp_op_tx, vdisp_op_rx) = mpsc::channel::<VirtualDisplayAsyncCompleted>(32);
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

    let (tracing_log_rx, tracing_log_dropped, tracing_log_guard) =
        crate::logging::register_diagnostic_log_sink();
    let (stopped_tx, stopped_rx) = watch::channel(false);

    let loop_handle = spawn_event_loop(EventLoopContext {
        core,
        main_tcp_listener,
        discovery_rx,
        tray_action_rx,
        gui_rx,
        render_rx,
        transport_tx,
        transport_rx,
        confirm_timeout_rx,
        control_rx,
        udp_probe_stats_rx,
        stream_telemetry_rx,
        vr_complete_rx,
        cursor_style_rx,
        vdisp_op_rx,
        host_capture_crit_rx,
        host_capture_motion_rx,
        host_capture_motion_slot,
        caps_probe_rx,
        caps_probe_pending,
        watch_openxr_disk_state,
        keepalive_interval,
        dial_timeout,
        #[cfg(test)]
        simulate_unresponsive_dial,
        clipboard_poll_interval,
        mdns_handle,
        aux_tasks,
        render_shutdown_tx,
        runtime_paths_for_cleanup,
        openxr_sockets_for_cleanup,
        openxr_state_lock_guard,
        tracing_log_rx,
        tracing_log_dropped,
        tracing_log_guard,
        stopped_tx,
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
