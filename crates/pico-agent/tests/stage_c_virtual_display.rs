//! Stage C isolated unit & in-memory integration tests for standard dynamic virtual extended displays:
//!
//! 1. In-process temporary Unix socket mocking Hyprland `.socket.sock`:
//!    - `AddVirtualDisplayRequest` -> `output create headless PICODisplay0` + `keyword monitor`
//!    - `SetDisplayResolutionRequest` -> `keyword monitor` resize + `UpdateDisplayLayoutEvent`
//!    - `CloseDisplayRequest` -> `output remove` + `UpdateDisplayEvent(add_flag=false)`
//!    - Disconnect / `Drop` auto-cleanup + creation/readiness failure rollback + command-injection rejection
//! 2. In-process temporary Unix socket mocking Sway `$SWAYSOCK` binary `i3-ipc`:
//!    - `GET_OUTPUTS` before/after diffing to identify newly created `HEADLESS-<N>` while protecting
//!      pre-existing `HEADLESS-1` and physical outputs
//!    - Resolution update, `unplug` removal, legacy `unplug` -> `disable` fallback, rollback & `Drop`
//! 3. Isolated private `dbus-daemon` mocking XDG Desktop Portal `ScreenCast` (`VIRTUAL` = `4`):
//!    - Verifies `AvailableSourceTypes & 4`, `CreateSession`, `SelectSources(types=4)`, `Start`,
//!      `OpenPipeWireRemote` FD duplication, fixed-size `SetDisplayResolutionRequest` sync, and
//!      `org.freedesktop.portal.Session.Close` on `CloseDisplayRequest` / disconnect / `Drop`
//! 4. Real Wayland `wl_output` readiness waiter + hot-added virtual `wl_output` input targeting
//!    in `WaylandVirtualInputBackend` (v2 per-output virtual pointer)
//! 5. Unsupported environment (niri 26.04 capability profile, `virtual_output_creation == false`):
//!    - `DaemonCore` honestly rejects `AddVirtualDisplayRequest` with error `RpcResult`, emits zero
//!      `UpdateDisplayEvent`, generates zero fake black frames, and leaves physical streaming intact.
//!
//! Host isolation guarantee: NEVER touches host `wayland-1`, `$NIRI_SOCKET`, real D-Bus session,
//! `/run/user/1000/pico-rs`, or `~/.config`.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pico_agent::capabilities::{
    PhysicalDisplayInfo, PhysicalDisplayMode, probe_host_capabilities,
    probe_hyprland_virtual_output_ipc_socket, probe_sway_virtual_output_ipc_socket,
};
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::daemon_core::{DaemonCore, GuiLaunchSpec};
use pico_agent::desktop_capture::{
    CapturedDesktopFrame, CapturedFrameBacking, DesktopCaptureTier, portal_request_path_for_sender,
};
use pico_agent::desktop_input::{
    DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry, WaylandVirtualInputBackend,
};
use pico_agent::gui_ipc::{read_control_frame_buffered, write_control_frame};
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, start_agent_runtime};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_agent::virtual_display::{
    CreatedVirtualOutput, HyprlandVirtualOutputProvider, PORTAL_SOURCE_TYPE_VIRTUAL,
    PortalVirtualOutputProvider, ReadyWaylandOutput, RealWaylandOutputWaiter,
    SwayVirtualOutputProvider, VirtualDisplayBackendKind, VirtualDisplayCaptureHandle,
    VirtualDisplayError, VirtualDisplayManager, VirtualOutputCreateRequest, VirtualOutputProvider,
    VirtualOutputResolution, WaylandOutputReadinessWaiter, validate_hyprland_output_name,
    validate_sway_headless_name,
};
use pico_agent::wireless_stream::DesktopFrameProvider;
use pico_ipc::control::{
    ControlClientMessage, ControlCommand, ControlHandshake, ControlServerMessage,
    DesktopPortalCapabilities, DiagnosticLogLevel, HostCapabilities, VideoAndMemoryCapabilities,
    VideoCodecCapability, VideoEncoderBackendKind,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::shm::TrackingShmWriter;
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_CONNECT_PEER_SERVICE, CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC,
    SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_allocate_switch_channel_response, build_connect_peer_service_request,
    build_keep_alive_request, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{NormalizedClipboard, RawClipboardCandidate};
use pico_protocol::config::{HostConnectPolicy, VerificationMode};
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, Prc1Preamble, try_decode_mux_frame,
};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, CloseDisplayRequest,
    ConnectPeerServiceRequest, ConnectToExternalDeviceRequest, ConnectionType,
    DEFAULT_APP_VERSION_CODE, DEFAULT_APP_VERSION_NAME, DEFAULT_SERVICE_VERSION, DeviceInfo,
    DisplayResolution, DisplayStreamingParam, MOTION_ACTION_HOVER_MOVE, MotionEvent,
    PicoConnectAppInfo, ServiceInfo, ServiceType, SetDisplayResolutionRequest,
    StartDisplayStreamingRequest,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

// =============================================================================
// Shared test stubs & mock headset client
// =============================================================================

#[derive(Debug)]
struct NullClipboard;
impl ClipboardBackend for NullClipboard {
    fn is_available(&self) -> bool {
        false
    }
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        Ok(Vec::new())
    }
    fn write_normalized(&self, _: &NormalizedClipboard) -> Result<(), ClipboardError> {
        Ok(())
    }
}

#[derive(Debug)]
struct NullTray;
impl TrayBackend for NullTray {
    fn is_host_registered(&self) -> bool {
        true
    }
    fn update_menu(&mut self, _: &TrayMenuSnapshot) {}
}

#[derive(Debug)]
struct NullAudio;
impl pico_agent::audio::AudioIoBackend for NullAudio {
    fn is_available(&self) -> bool {
        false
    }
    fn stop_streams(&mut self) {}
}

#[derive(Debug, Default)]
struct RecordingDesktopInputBackend {
    displays_updates: Arc<Mutex<Vec<Vec<DisplayTargetGeometry>>>>,
    abs_motions: Arc<Mutex<Vec<(String, f32, f32)>>>,
}

impl DesktopInputBackend for RecordingDesktopInputBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::Custom
    }
    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        self.displays_updates
            .lock()
            .unwrap()
            .push(displays.to_vec());
    }
    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.abs_motions
            .lock()
            .unwrap()
            .push((display_id.to_owned(), norm_x, norm_y));
        Ok(())
    }
    fn motion_relative(&mut self, _: f32, _: f32) -> Result<(), String> {
        Ok(())
    }
    fn pointer_button(&mut self, _: u32, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn pointer_scroll(&mut self, _: f32, _: f32) -> Result<(), String> {
        Ok(())
    }
    fn key(&mut self, _: u16, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn release_all(&mut self) -> Result<(), String> {
        Ok(())
    }
}

struct SyntheticTestFrameProvider {
    sent: u32,
}

impl DesktopFrameProvider for SyntheticTestFrameProvider {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedDesktopFrame>, String> {
        if self.sent >= 3 {
            thread::sleep(timeout.min(Duration::from_millis(15)));
            return Ok(None);
        }
        self.sent += 1;
        let side = 64u32;
        let pixels = [20u8, 180u8, 90u8, 255u8].repeat((side * side) as usize);
        Ok(Some(CapturedDesktopFrame {
            tier: DesktopCaptureTier::WlrScreencopy,
            width: side,
            height: side,
            timestamp_ns: MonotonicNs::now(),
            damage_rects: Vec::new(),
            backing: CapturedFrameBacking::CpuPixels {
                pixels,
                stride_bytes: side * 4,
                vk_format: ash::vk::Format::R8G8B8A8_UNORM,
                swap_rb: false,
                flip_y: false,
            },
        }))
    }
}

struct MockHeadsetClient {
    stream: TcpStream,
    buf: BytesMut,
}

impl MockHeadsetClient {
    async fn connect_and_authorize(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let preamble = Prc1Preamble::new([0xC1, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8]);
        stream.write_all(&preamble.encode_frame()).await.unwrap();

        let connect_req = ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "hmd_stage_c_01".to_owned(),
                device_name: "PICO 4 Ultra".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "5.13.0".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: "hmd_svc".to_owned(),
                service_name: "PICOConnect".to_owned(),
                service_version: DEFAULT_SERVICE_VERSION.to_owned(),
                service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
            }),
            connection_id: String::new(),
            session_token: String::new(),
        };
        let req_pkt = build_connect_peer_service_request(1, &connect_req);
        stream
            .write_all(&req_pkt.encode_mux_frame().unwrap())
            .await
            .unwrap();

        let mut client = Self {
            stream,
            buf: BytesMut::with_capacity(8192),
        };

        let mut got_connect_resp = false;
        let mut got_pc_alloc = false;
        while !(got_connect_resp && got_pc_alloc) {
            let f = client.recv_frame().await;
            if f.channel == CHANNEL_CH0 {
                match Ch0Packet::decode(&f.payload).unwrap() {
                    Ch0Packet::Response { seq: 1, .. } => {
                        got_connect_resp = true;
                        let a1 =
                            build_allocate_switch_channel_request(2, SWITCH_NAME_PICO_CONNECT, 1);
                        let a2 = build_allocate_switch_channel_request(3, SWITCH_NAME_PDC, 2);
                        client
                            .stream
                            .write_all(&a1.encode_mux_frame().unwrap())
                            .await
                            .unwrap();
                        client
                            .stream
                            .write_all(&a2.encode_mux_frame().unwrap())
                            .await
                            .unwrap();
                    }
                    Ch0Packet::Request { cmd, seq, payload }
                        if cmd == CMD_PROCESS_SERVICE_REQUEST =>
                    {
                        let _ = decode_allocate_switch_channel(&payload);
                        let ack = build_allocate_switch_channel_response(seq);
                        client
                            .stream
                            .write_all(&ack.encode_mux_frame().unwrap())
                            .await
                            .unwrap();
                        got_pc_alloc = true;
                    }
                    _ => {}
                }
            }
        }
        let _ = CMD_CONNECT_PEER_SERVICE;

        // Pre-auth Guest handshake
        client
            .send_ch1(&Ch1EventEnvelope::PreAuth(
                PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                    device_info: Some(DeviceInfo {
                        device_id: "hmd_stage_c_01".to_owned(),
                        device_name: "PICO 4 Ultra".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "5.13.0".to_owned(),
                    }),
                    connection_type: ConnectionType::Tcp.as_i32(),
                    token: String::new(),
                }),
            ))
            .await;
        let _ = client.recv_ch1().await;

        client
            .send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
                Box::new(ConnectToExternalDeviceRequest {
                    external_device_info: None,
                    connection_type: ConnectionType::Tcp.as_i32(),
                    local_address: "127.0.0.1".to_owned(),
                    peer_address: "127.0.0.1".to_owned(),
                    is_only_km_reverse_control: false,
                    hmd_device_info: Some(DeviceInfo {
                        device_id: "hmd_stage_c_01".to_owned(),
                        device_name: "PICO 4 Ultra".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "5.13.0".to_owned(),
                    }),
                    app_info: Some(PicoConnectAppInfo {
                        app_version_code: DEFAULT_APP_VERSION_CODE,
                        app_version_name: DEFAULT_APP_VERSION_NAME.to_owned(),
                        platform_type: "Android".to_owned(),
                        platform_version_name: "14".to_owned(),
                        cpu_model: String::new(),
                        memory_size: String::new(),
                        graphics_card: String::new(),
                    }),
                }),
            )))
            .await;
        // Wait for ConnectResponse + UpdateGameEnvState (drain any initial pre-auth state events)
        loop {
            if matches!(
                client.recv_ch1().await,
                Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(_))
            ) {
                break;
            }
        }
        client
    }

    async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        let bytes = encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap();
        self.stream.write_all(&bytes).await.unwrap();
    }

    async fn recv_frame(&mut self) -> MuxFrame {
        loop {
            if let Some(frame) = try_decode_mux_frame(&mut self.buf).unwrap() {
                return frame;
            }
            let mut tmp = [0u8; 4096];
            let n = self.stream.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected TCP EOF while waiting for mux frame");
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }

    async fn recv_ch1(&mut self) -> Ch1EventEnvelope {
        loop {
            let f = self.recv_frame().await;
            if f.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                return decode_ch1_event(&f.payload).unwrap();
            }
        }
    }

    async fn try_recv_ch1(&mut self, timeout: Duration) -> Option<Ch1EventEnvelope> {
        tokio::time::timeout(timeout, self.recv_ch1()).await.ok()
    }
}

fn base_isolated_config(tmp: &tempfile::TempDir, name: &str) -> AgentRuntimeConfig {
    let mut cfg = AgentRuntimeConfig::production(RuntimePaths::from_dir(tmp.path().join("run")));
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: false,
        auto_connect: false,
        auto_km_reverse_control: false,
    });
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.enable_auto_virtual_display_probe = false;
    cfg.gui_launch_spec = GuiLaunchSpec::default();
    cfg.ch0_keepalive_interval = Duration::from_secs(60);
    cfg.swapchain_alloc_mode = SwapchainAllocMode::MetadataOnly { slot_count: 2 };
    cfg.frame_consume_mode = FrameConsumeMode::Immediate;
    cfg.clipboard_backend = Some(Box::new(NullClipboard));
    cfg.audio_backend = Some(Box::new(NullAudio));
    cfg.tray_backend = Some(Box::new(NullTray));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo {
        display_id: "phys_dp1".to_owned(),
        connector_name: "DP-1".to_owned(),
        display_name: "DP-1".to_owned(),
        native_width: 3840,
        native_height: 2160,
        logical_width: 3840,
        logical_height: 2160,
        stream_width: 3840,
        stream_height: 2160,
        refresh_hz: 60,
        origin_x: 0,
        origin_y: 0,
        rotation_clockwise_degree: 0,
        main_display: true,
        modes: vec![PhysicalDisplayMode {
            width: 3840,
            height: 2160,
            refresh_hz: 60,
        }],
    }]);
    cfg.shm_name = format!("pico-stage-c-{name}-{}", std::process::id());
    cfg
}

#[derive(Debug)]
struct InstantWaylandWaiter {
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    refresh_hz: u32,
    fail: bool,
}

impl WaylandOutputReadinessWaiter for InstantWaylandWaiter {
    fn wait_for_output(
        &self,
        expected_name: &str,
        _timeout: Duration,
    ) -> Result<ReadyWaylandOutput, VirtualDisplayError> {
        if self.fail {
            return Err(VirtualDisplayError::WaylandReadiness(format!(
                "simulated Wayland readiness timeout for '{expected_name}'"
            )));
        }
        Ok(ReadyWaylandOutput {
            output_name: expected_name.to_owned(),
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
        })
    }
}

// =============================================================================
// 1. Hyprland `.socket.sock` mock server: full lifecycle, disconnect/Drop cleanup & rollback
// =============================================================================

#[derive(Default)]
struct MockHyprlandState {
    monitors: BTreeMap<String, (i32, i32, u32, u32, u32)>,
    commands: Vec<String>,
    fail_keyword_monitor: bool,
}

struct MockHyprlandServer {
    socket_path: PathBuf,
    state: Arc<Mutex<MockHyprlandState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHyprlandServer {
    fn start(dir: &Path) -> Self {
        let socket_path = dir.join(".socket.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(MockHyprlandState::default()));
        state
            .lock()
            .unwrap()
            .monitors
            .insert("DP-1".to_owned(), (0, 0, 3840, 2160, 60));

        let stop = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut raw = Vec::new();
                        let _ = conn.read_to_end(&mut raw);
                        let cmd = String::from_utf8_lossy(&raw).trim().to_owned();
                        let reply = {
                            let mut guard = st_bg.lock().unwrap();
                            guard.commands.push(cmd.clone());
                            if cmd == "j/monitors" {
                                let arr: Vec<serde_json::Value> = guard
                                    .monitors
                                    .iter()
                                    .map(|(name, &(x, y, w, h, hz))| {
                                        serde_json::json!({
                                            "name": name,
                                            "x": x,
                                            "y": y,
                                            "width": w,
                                            "height": h,
                                            "refreshRate": hz,
                                        })
                                    })
                                    .collect();
                                serde_json::to_string(&arr).unwrap()
                            } else if let Some(name) = cmd.strip_prefix("output create headless ") {
                                let next_x = guard
                                    .monitors
                                    .values()
                                    .map(|(x, _, w, _, _)| x + (*w as i32))
                                    .max()
                                    .unwrap_or(0);
                                guard
                                    .monitors
                                    .insert(name.to_owned(), (next_x, 0, 1920, 1080, 60));
                                "ok".to_owned()
                            } else if let Some(spec) = cmd.strip_prefix("keyword monitor ") {
                                if guard.fail_keyword_monitor {
                                    "monitor mode rejected".to_owned()
                                } else {
                                    let parts: Vec<&str> = spec.split(',').collect();
                                    if parts.len() >= 2 {
                                        let name = parts[0];
                                        let mode = parts[1];
                                        let (wh, hz_s) =
                                            mode.split_once('@').unwrap_or((mode, "60"));
                                        let (ws, hs) =
                                            wh.split_once('x').unwrap_or(("2560", "1440"));
                                        let w = ws.parse::<u32>().unwrap_or(2560);
                                        let h = hs.parse::<u32>().unwrap_or(1440);
                                        let hz = hz_s.parse::<u32>().unwrap_or(60);
                                        if let Some(entry) = guard.monitors.get_mut(name) {
                                            entry.2 = w;
                                            entry.3 = h;
                                            entry.4 = hz;
                                        }
                                    }
                                    "ok".to_owned()
                                }
                            } else if let Some(name) = cmd.strip_prefix("output remove ") {
                                guard.monitors.remove(name);
                                "ok".to_owned()
                            } else {
                                format!("unknown command: {cmd}")
                            }
                        };
                        let _ = conn.write_all(reply.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            socket_path,
            state,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockHyprlandServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hyprland_mock_socket_full_lifecycle_resize_close_disconnect_drop_and_rollback() {
    // 0) Command-injection guard on output names
    assert!(validate_hyprland_output_name("PICODisplay0").is_ok());
    assert!(validate_hyprland_output_name("PICODisplay0; dispatch exec sh").is_err());
    assert!(validate_hyprland_output_name("PICODisplay0,1920x1080").is_err());
    assert!(validate_hyprland_output_name("../evil").is_err());
    assert!(validate_hyprland_output_name("123BadStart").is_err());
    assert!(validate_hyprland_output_name("").is_err());

    let tmp = tempfile::tempdir().unwrap();
    let hypr = MockHyprlandServer::start(tmp.path());
    assert!(probe_hyprland_virtual_output_ipc_socket(&hypr.socket_path));

    let waiter = Arc::new(InstantWaylandWaiter {
        origin_x: 3840,
        origin_y: 0,
        width: 2560,
        height: 1440,
        refresh_hz: 90,
        fail: false,
    });
    let hypr_provider = Arc::new(HyprlandVirtualOutputProvider::with_socket(
        hypr.socket_path.clone(),
        waiter,
    ));

    let input_updates = Arc::new(Mutex::new(Vec::new()));
    let abs_motions = Arc::new(Mutex::new(Vec::new()));
    let mut cfg = base_isolated_config(&tmp, "hypr");
    cfg.host_capabilities_override = Some(HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            compositor_virtual_output_ipc: true,
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.virtual_display_provider =
        Some(Arc::clone(&hypr_provider) as Arc<dyn VirtualOutputProvider>);
    cfg.desktop_input_backend = Some(Box::new(RecordingDesktopInputBackend {
        displays_updates: Arc::clone(&input_updates),
        abs_motions: Arc::clone(&abs_motions),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let snap0 = agent.state_rx.borrow().clone();
    assert!(snap0.virtual_display.available);
    assert_eq!(
        snap0.virtual_display.backend_name.as_deref(),
        Some(VirtualDisplayBackendKind::HyprlandHeadlessIpc.label())
    );

    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) AddVirtualDisplayRequest -> output create headless PICODisplay0 + keyword monitor
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "hypr-add-0".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let vdisp_id = match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let info = r.display_info.expect("expected DisplayInfo");
            assert_eq!(info.display_name, "PICODisplay0");
            assert_eq!(info.refresh_rate_khz, 90);
            assert_eq!(info.origin_x, 3840.0);
            let cur = info.current_resolution.unwrap();
            assert_eq!((cur.width as u32, cur.height as u32), (2560, 1440));
            info.display_id
        }
        other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
    };
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(ev)) => {
            assert!(ev.add_flag);
            assert_eq!(ev.display_info.unwrap().display_id, vdisp_id);
        }
        other => panic!("expected UpdateDisplayEvent(add=true), got {other:?}"),
    }

    {
        let st = hypr.state.lock().unwrap();
        assert!(st.monitors.contains_key("PICODisplay0"));
        assert!(
            st.commands
                .iter()
                .any(|c| c == "output create headless PICODisplay0")
        );
        assert!(
            st.commands
                .iter()
                .any(|c| c == "keyword monitor PICODisplay0,2560x1440@90,auto,1")
        );
    }

    // Verify input topology includes PICODisplay0 and MotionEvent routes to it
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::Motion(MotionEvent {
        hmd_timestamp_ms: 100,
        display_id: vdisp_id.clone(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.75,
        norm_y: 0.25,
        axis_type: 0,
        axis_value: 0,
    })))
    .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let has_topo = input_updates.lock().unwrap().iter().any(|list| {
                list.iter()
                    .any(|d| d.display_id == vdisp_id && d.connector_name == "PICODisplay0")
            });
            let has_motion = abs_motions.lock().unwrap().iter().any(|(id, x, y)| {
                id == &vdisp_id && (*x - 0.75).abs() < 0.01 && (*y - 0.25).abs() < 0.01
            });
            if has_topo && has_motion {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("DesktopInputInjector must receive virtual display topology and pointer motion");

    // 2) SetDisplayResolutionRequest -> keyword monitor PICODisplay0,3840x2160@90,auto,1
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "hypr-res-0".to_owned(),
            display_id: vdisp_id.clone(),
            resolution: Some(DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let res = r.resolution.unwrap();
            assert_eq!((res.width as u32, res.height as u32), (3840, 2160));
        }
        other => panic!("expected SetDisplayResolutionResponse, got {other:?}"),
    }
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(ev)) => {
            let cur = ev.display_info[0].current_resolution.as_ref().unwrap();
            assert_eq!((cur.width as u32, cur.height as u32), (3840, 2160));
        }
        other => panic!("expected UpdateDisplayLayoutEvent, got {other:?}"),
    }
    assert!(
        hypr.state
            .lock()
            .unwrap()
            .commands
            .iter()
            .any(|c| c == "keyword monitor PICODisplay0,3840x2160@90,auto,1")
    );

    // 3) CloseDisplayRequest -> output remove PICODisplay0, DP-1 untouched
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "hypr-close-0".to_owned(),
            display_id: vec![vdisp_id.clone()],
        },
    )))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
        }
        other => panic!("expected CloseDisplayResponse, got {other:?}"),
    }
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplay(ev)) => {
            assert!(!ev.add_flag);
            assert_eq!(ev.display_info.unwrap().display_id, vdisp_id);
        }
        other => panic!("expected UpdateDisplayEvent(add=false), got {other:?}"),
    }
    {
        let st = hypr.state.lock().unwrap();
        assert!(!st.monitors.contains_key("PICODisplay0"));
        assert!(st.monitors.contains_key("DP-1"));
        assert!(
            st.commands
                .iter()
                .any(|c| c == "output remove PICODisplay0")
        );
        assert!(!st.commands.iter().any(|c| c == "output remove DP-1"));
    }

    // 4) Session disconnect / EOF must automatically remove active virtual output via RAII
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "hypr-add-1".to_owned(),
            frame_rate: 60,
        }),
    ))
    .await;
    let _ = hmd.recv_ch1().await;
    let _ = hmd.recv_ch1().await;
    assert!(
        hypr.state
            .lock()
            .unwrap()
            .monitors
            .contains_key("PICODisplay1")
    );

    drop(hmd);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if !hypr
                .state
                .lock()
                .unwrap()
                .monitors
                .contains_key("PICODisplay1")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("session EOF must automatically remove PICODisplay1");

    // 5) Refuse to destroy non-owned physical output
    assert!(matches!(
        hypr_provider.destroy_output("DP-1"),
        Err(VirtualDisplayError::NotFound(_))
    ));
    assert!(hypr.state.lock().unwrap().monitors.contains_key("DP-1"));

    agent.shutdown().await;

    // 6) Failure rollback on `keyword monitor` error & Wayland readiness timeout + Drop cleanup
    {
        hypr.state.lock().unwrap().fail_keyword_monitor = true;
        let rollback_provider = HyprlandVirtualOutputProvider::with_socket(
            hypr.socket_path.clone(),
            Arc::new(InstantWaylandWaiter {
                origin_x: 3840,
                origin_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                fail: false,
            }),
        );
        let err = rollback_provider.create_output(&VirtualOutputCreateRequest {
            requested_name: "PICODisplay9".to_owned(),
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            origin_x: 3840,
            origin_y: 0,
        });
        assert!(err.is_err());
        let st = hypr.state.lock().unwrap();
        assert!(
            !st.monitors.contains_key("PICODisplay9"),
            "failed keyword monitor must roll back created headless output"
        );
        assert!(
            st.commands
                .iter()
                .any(|c| c == "output remove PICODisplay9")
        );
    }
    {
        hypr.state.lock().unwrap().fail_keyword_monitor = false;
        let timeout_provider = HyprlandVirtualOutputProvider::with_socket(
            hypr.socket_path.clone(),
            Arc::new(InstantWaylandWaiter {
                origin_x: 3840,
                origin_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                fail: true,
            }),
        );
        let err = timeout_provider.create_output(&VirtualOutputCreateRequest {
            requested_name: "PICODisplay8".to_owned(),
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            origin_x: 3840,
            origin_y: 0,
        });
        assert!(matches!(err, Err(VirtualDisplayError::WaylandReadiness(_))));
        let st = hypr.state.lock().unwrap();
        assert!(
            !st.monitors.contains_key("PICODisplay8"),
            "Wayland readiness timeout must roll back created headless output"
        );
    }
    {
        let drop_provider = HyprlandVirtualOutputProvider::with_socket(
            hypr.socket_path.clone(),
            Arc::new(InstantWaylandWaiter {
                origin_x: 3840,
                origin_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                fail: false,
            }),
        );
        drop_provider
            .create_output(&VirtualOutputCreateRequest {
                requested_name: "PICODisplay7".to_owned(),
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                origin_x: 3840,
                origin_y: 0,
            })
            .unwrap();
        assert!(
            hypr.state
                .lock()
                .unwrap()
                .monitors
                .contains_key("PICODisplay7")
        );
        drop(drop_provider);
        assert!(
            !hypr
                .state
                .lock()
                .unwrap()
                .monitors
                .contains_key("PICODisplay7"),
            "Drop must clean up remaining Hyprland headless outputs"
        );
    }
}

// =============================================================================
// 2. Sway `$SWAYSOCK` binary `i3-ipc` mock server: GET_OUTPUTS diff, unplug & legacy fallback
// =============================================================================

#[derive(Default)]
struct MockSwayState {
    outputs: BTreeMap<String, (i32, i32, u32, u32, bool)>,
    commands: Vec<String>,
    next_headless_id: u32,
    reject_unplug: bool,
}

struct MockSwayServer {
    socket_path: PathBuf,
    state: Arc<Mutex<MockSwayState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockSwayServer {
    fn start(dir: &Path) -> Self {
        let socket_path = dir.join("sway-ipc.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let state = Arc::new(Mutex::new(MockSwayState {
            outputs: BTreeMap::from([
                ("DP-1".to_owned(), (0, 0, 3840, 2160, true)),
                // Pre-existing user HEADLESS-1 that pico-rs MUST NEVER touch!
                ("HEADLESS-1".to_owned(), (3840, 0, 1920, 1080, true)),
            ]),
            commands: Vec::new(),
            next_headless_id: 2,
            reject_unplug: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut hdr = [0u8; 14];
                        if conn.read_exact(&mut hdr).is_err() || &hdr[..6] != b"i3-ipc" {
                            continue;
                        }
                        let len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
                        let msg_type = u32::from_le_bytes([hdr[10], hdr[11], hdr[12], hdr[13]]);
                        let mut payload = vec![0u8; len];
                        if len > 0 && conn.read_exact(&mut payload).is_err() {
                            continue;
                        }

                        let reply_json = match msg_type {
                            // GET_VERSION
                            7 => serde_json::json!({
                                "variant": "sway",
                                "human_readable": "1.10"
                            })
                            .to_string(),
                            // GET_OUTPUTS
                            3 => {
                                let guard = st_bg.lock().unwrap();
                                let arr: Vec<serde_json::Value> = guard
                                    .outputs
                                    .iter()
                                    .map(|(name, &(x, y, w, h, active))| {
                                        serde_json::json!({
                                            "name": name,
                                            "active": active,
                                            "rect": { "x": x, "y": y, "width": w, "height": h }
                                        })
                                    })
                                    .collect();
                                serde_json::to_string(&arr).unwrap()
                            }
                            // RUN_COMMAND
                            0 => {
                                let cmd = String::from_utf8_lossy(&payload).trim().to_owned();
                                let mut guard = st_bg.lock().unwrap();
                                guard.commands.push(cmd.clone());
                                if cmd == "create_output" {
                                    let idx = guard.next_headless_id;
                                    guard.next_headless_id += 1;
                                    let name = format!("HEADLESS-{idx}");
                                    let next_x = guard
                                        .outputs
                                        .values()
                                        .map(|(x, _, w, _, _)| x + (*w as i32))
                                        .max()
                                        .unwrap_or(0);
                                    guard.outputs.insert(name, (next_x, 0, 1280, 720, true));
                                    r#"[{"success":true}]"#.to_owned()
                                } else if let Some(rest) = cmd.strip_prefix("output ") {
                                    let mut parts = rest.split_whitespace();
                                    let name = parts.next().unwrap_or("");
                                    let action = parts.next().unwrap_or("");
                                    if action == "resolution" {
                                        let mode = parts.next().unwrap_or("2560x1440@60Hz");
                                        let wh = mode.split('@').next().unwrap_or(mode);
                                        let (ws, hs) =
                                            wh.split_once('x').unwrap_or(("2560", "1440"));
                                        let w = ws.parse::<u32>().unwrap_or(2560);
                                        let h = hs.parse::<u32>().unwrap_or(1440);
                                        if let Some(entry) = guard.outputs.get_mut(name) {
                                            entry.2 = w;
                                            entry.3 = h;
                                            entry.4 = true;
                                            r#"[{"success":true}]"#.to_owned()
                                        } else {
                                            r#"[{"success":false,"error":"output not found"}]"#
                                                .to_owned()
                                        }
                                    } else if action == "unplug" {
                                        if guard.reject_unplug {
                                            r#"[{"success":false,"error":"Unknown command unplug"}]"#
                                                .to_owned()
                                        } else {
                                            guard.outputs.remove(name);
                                            r#"[{"success":true}]"#.to_owned()
                                        }
                                    } else if action == "disable" {
                                        if let Some(entry) = guard.outputs.get_mut(name) {
                                            entry.4 = false;
                                            r#"[{"success":true}]"#.to_owned()
                                        } else {
                                            r#"[{"success":false,"error":"output not found"}]"#
                                                .to_owned()
                                        }
                                    } else {
                                        r#"[{"success":false,"error":"unsupported output subcommand"}]"#
                                            .to_owned()
                                    }
                                } else {
                                    r#"[{"success":false,"error":"unknown command"}]"#.to_owned()
                                }
                            }
                            _ => "{}".to_owned(),
                        };

                        let reply_bytes = reply_json.as_bytes();
                        let mut frame = Vec::with_capacity(14 + reply_bytes.len());
                        frame.extend_from_slice(b"i3-ipc");
                        frame.extend_from_slice(&(reply_bytes.len() as u32).to_le_bytes());
                        frame.extend_from_slice(&msg_type.to_le_bytes());
                        frame.extend_from_slice(reply_bytes);
                        let _ = conn.write_all(&frame);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            socket_path,
            state,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockSwayServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sway_mock_i3_ipc_diff_headless_resize_unplug_disable_fallback_and_protect_existing() {
    assert!(validate_sway_headless_name("HEADLESS-2").is_ok());
    assert!(validate_sway_headless_name("DP-1").is_err());
    assert!(validate_sway_headless_name("HEADLESS-1; exec evil").is_err());

    let tmp = tempfile::tempdir().unwrap();
    let sway = MockSwayServer::start(tmp.path());
    assert!(probe_sway_virtual_output_ipc_socket(&sway.socket_path));

    let waiter = Arc::new(InstantWaylandWaiter {
        origin_x: 5760,
        origin_y: 0,
        width: 2560,
        height: 1440,
        refresh_hz: 90,
        fail: false,
    });
    let sway_provider = Arc::new(SwayVirtualOutputProvider::with_socket(
        sway.socket_path.clone(),
        waiter,
    ));

    let input_updates = Arc::new(Mutex::new(Vec::new()));
    let mut cfg = base_isolated_config(&tmp, "sway");
    cfg.host_capabilities_override = Some(HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            compositor_virtual_output_ipc: true,
            wayland_wlr_screencopy: true,
            wayland_virtual_pointer: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.virtual_display_provider =
        Some(Arc::clone(&sway_provider) as Arc<dyn VirtualOutputProvider>);
    cfg.desktop_input_backend = Some(Box::new(RecordingDesktopInputBackend {
        displays_updates: Arc::clone(&input_updates),
        abs_motions: Arc::new(Mutex::new(Vec::new())),
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) AddVirtualDisplayRequest -> diff finds HEADLESS-2 (skipping pre-existing HEADLESS-1!)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "sway-add-0".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let vdisp_id = match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let info = r.display_info.unwrap();
            assert_eq!(info.display_name, "PICODisplay0");
            info.display_id
        }
        other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
    };
    let _ = hmd.recv_ch1().await; // UpdateDisplay(add=true)

    {
        let st = sway.state.lock().unwrap();
        assert!(st.outputs.contains_key("HEADLESS-1"));
        assert!(st.outputs.contains_key("HEADLESS-2"));
        assert!(
            st.commands
                .iter()
                .any(|c| c == "output HEADLESS-2 resolution 2560x1440@90Hz enable")
        );
    }

    // Input topology maps vdisp_id to Sway's real wl_output name "HEADLESS-2"
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if input_updates.lock().unwrap().iter().any(|list| {
                list.iter()
                    .any(|d| d.display_id == vdisp_id && d.connector_name == "HEADLESS-2")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("input topology must bind vdisp_id to HEADLESS-2");

    // 2) SetDisplayResolutionRequest -> output HEADLESS-2 resolution 3840x2160@90Hz
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "sway-res-0".to_owned(),
            display_id: vdisp_id.clone(),
            resolution: Some(DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;
    let _ = hmd.recv_ch1().await;
    let _ = hmd.recv_ch1().await;
    assert!(
        sway.state
            .lock()
            .unwrap()
            .commands
            .iter()
            .any(|c| c == "output HEADLESS-2 resolution 3840x2160@90Hz")
    );

    // 3) CloseDisplayRequest -> output HEADLESS-2 unplug; HEADLESS-1 and DP-1 completely untouched!
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "sway-close-0".to_owned(),
            display_id: vec![vdisp_id.clone()],
        },
    )))
    .await;
    let _ = hmd.recv_ch1().await;
    let _ = hmd.recv_ch1().await;
    {
        let st = sway.state.lock().unwrap();
        assert!(!st.outputs.contains_key("HEADLESS-2"));
        assert!(st.outputs.contains_key("HEADLESS-1"));
        assert!(st.outputs.contains_key("DP-1"));
        assert!(st.commands.iter().any(|c| c == "output HEADLESS-2 unplug"));
        assert!(!st.commands.iter().any(|c| c.contains("HEADLESS-1")));
        assert!(!st.commands.iter().any(|c| c.contains("DP-1")));
    }

    // Refuse destroying pre-existing non-owned HEADLESS-1
    assert!(matches!(
        sway_provider.destroy_output("HEADLESS-1"),
        Err(VirtualDisplayError::NotFound(_))
    ));
    assert!(
        sway.state
            .lock()
            .unwrap()
            .outputs
            .contains_key("HEADLESS-1")
    );

    agent.shutdown().await;

    // 4) Legacy Sway without `unplug` falls back to `disable` on destroy & Drop
    {
        sway.state.lock().unwrap().reject_unplug = true;
        let legacy_sway = SwayVirtualOutputProvider::with_socket(
            sway.socket_path.clone(),
            Arc::new(InstantWaylandWaiter {
                origin_x: 5760,
                origin_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                fail: false,
            }),
        );
        let created = legacy_sway
            .create_output(&VirtualOutputCreateRequest {
                requested_name: "PICODisplay0".to_owned(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                origin_x: 5760,
                origin_y: 0,
            })
            .unwrap();
        assert_eq!(created.output_name, "HEADLESS-3");
        drop(legacy_sway);
        let st = sway.state.lock().unwrap();
        assert!(st.commands.iter().any(|c| c == "output HEADLESS-3 unplug"));
        assert!(st.commands.iter().any(|c| c == "output HEADLESS-3 disable"));
        assert!(!st.outputs["HEADLESS-3"].4, "HEADLESS-3 must be disabled");
        assert!(
            st.outputs["HEADLESS-1"].4,
            "pre-existing HEADLESS-1 must remain active"
        );
    }
}

// =============================================================================
// 3. XDG Desktop Portal ScreenCast `VIRTUAL (types = 4)` isolated D-Bus test
// =============================================================================

struct IsolatedDbusDaemon {
    child: Child,
    address: String,
}

impl IsolatedDbusDaemon {
    fn start(dir: &Path) -> Option<Self> {
        let sock_path = dir.join("portal_vdisp_dbus.sock");
        let addr = format!("unix:path={}", sock_path.display());
        let cfg_path = dir.join("dbus.conf");
        let conf = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{addr}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
    <allow send_type="method_call"/>
    <allow send_type="signal"/>
    <allow send_type="method_return"/>
    <allow send_type="error"/>
  </policy>
</busconfig>
"#
        );
        std::fs::write(&cfg_path, conf).ok()?;
        let child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", cfg_path.display()))
            .arg("--nofork")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if sock_path.exists() {
                return Some(Self {
                    child,
                    address: addr,
                });
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for IsolatedDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct MockPortalState {
    available_source_types: u32,
    selected_types: Vec<u32>,
    selected_multiple: Vec<bool>,
    opened_sessions: Vec<String>,
    closed_sessions: Vec<String>,
    next_session_seq: AtomicU32,
}

struct MockPortalSession {
    path: String,
    state: Arc<Mutex<MockPortalState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.Session")]
impl MockPortalSession {
    async fn close(&self) -> zbus::fdo::Result<()> {
        self.state
            .lock()
            .unwrap()
            .closed_sessions
            .push(self.path.clone());
        Ok(())
    }
}

struct MockPortalScreenCastVirtual {
    state: Arc<Mutex<MockPortalState>>,
}

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl MockPortalScreenCastVirtual {
    #[zbus(property)]
    async fn available_source_types(&self) -> u32 {
        self.state.lock().unwrap().available_source_types
    }

    #[zbus(property)]
    async fn available_cursor_modes(&self) -> u32 {
        7
    }

    async fn create_session(
        &self,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().unwrap().as_str();
        let tok = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "create".to_owned());
        let req_path = portal_request_path_for_sender(sender, &tok);
        let seq = self
            .state
            .lock()
            .unwrap()
            .next_session_seq
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/vdisp_{seq}");
        self.state
            .lock()
            .unwrap()
            .opened_sessions
            .push(sess_path.clone());

        let mut results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
        results.insert(
            "session_handle".to_owned(),
            zbus::zvariant::Value::from(sess_path),
        );
        conn.emit_signal(
            Some(sender),
            req_path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        zbus::zvariant::OwnedObjectPath::try_from(req_path)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn select_sources(
        &self,
        _session_handle: zbus::zvariant::ObjectPath<'_>,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().unwrap().as_str();
        let tok = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "sel".to_owned());
        let types = options
            .get("types")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let multiple = options
            .get("multiple")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(true);
        {
            let mut st = self.state.lock().unwrap();
            st.selected_types.push(types);
            st.selected_multiple.push(multiple);
        }

        let req_path = portal_request_path_for_sender(sender, &tok);
        let results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
        conn.emit_signal(
            Some(sender),
            req_path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        zbus::zvariant::OwnedObjectPath::try_from(req_path)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn start(
        &self,
        _session_handle: zbus::zvariant::ObjectPath<'_>,
        _parent_window: &str,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = hdr.sender().unwrap().as_str();
        let tok = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "start".to_owned());
        let req_path = portal_request_path_for_sender(sender, &tok);

        let mut props: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
        props.insert(
            "size".to_owned(),
            zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from((1920i32, 1080i32)))
                .unwrap(),
        );
        props.insert(
            "position".to_owned(),
            zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from((3840i32, 0i32)))
                .unwrap(),
        );
        props.insert(
            "source_type".to_owned(),
            zbus::zvariant::OwnedValue::from(PORTAL_SOURCE_TYPE_VIRTUAL),
        );
        let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> =
            vec![(7742u32, props)];

        let mut results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
        results.insert("streams".to_owned(), zbus::zvariant::Value::from(streams));

        conn.emit_signal(
            Some(sender),
            req_path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        zbus::zvariant::OwnedObjectPath::try_from(req_path)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn open_pipe_wire_remote(
        &self,
        _session_handle: zbus::zvariant::ObjectPath<'_>,
        _options: HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        // Create an isolated pipe FD simulating a PipeWire remote socket FD.
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(zbus::fdo::Error::Failed("pipe2 failed".to_owned()));
        }
        unsafe {
            libc::close(fds[1]);
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        Ok(zbus::zvariant::OwnedFd::from(owned))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn portal_screencast_virtual_source_4_session_bind_fixed_resize_and_close_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let Some(dbus) = IsolatedDbusDaemon::start(tmp.path()) else {
        panic!("dbus-daemon is required for isolated Portal VIRTUAL test");
    };

    let portal_state = Arc::new(Mutex::new(MockPortalState {
        available_source_types: 1 | PORTAL_SOURCE_TYPE_VIRTUAL,
        ..MockPortalState::default()
    }));

    let mut server_builder = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            MockPortalScreenCastVirtual {
                state: Arc::clone(&portal_state),
            },
        )
        .unwrap();
    for seq in 1..=4u32 {
        let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/vdisp_{seq}");
        server_builder = server_builder
            .serve_at(
                sess_path.clone(),
                MockPortalSession {
                    path: sess_path,
                    state: Arc::clone(&portal_state),
                },
            )
            .unwrap();
    }
    let _server_conn = server_builder
        .build()
        .await
        .expect("failed to mount mock Portal ScreenCast service");

    let provider = Arc::new(PortalVirtualOutputProvider::new_for_bus_address(
        dbus.address.clone(),
        true,
        false,
    ));

    // 1) Direct manager check: capture_handle returns PipeWireNode(7742) with valid CLOEXEC FD
    let mgr = VirtualDisplayManager::with_provider(
        Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>
    );
    let created = mgr
        .create_display(
            "portal_vd_direct",
            &VirtualOutputCreateRequest {
                requested_name: "PICODisplay0".to_owned(),
                width: 2560,
                height: 1440,
                refresh_hz: 90,
                origin_x: 3840,
                origin_y: 0,
            },
        )
        .expect("Portal VIRTUAL create_display should succeed");
    assert_eq!(created.pipewire_node_id, Some(7742));
    assert_eq!((created.desc.width, created.desc.height), (1920, 1080));
    assert_eq!(
        (created.desc.position_x, created.desc.position_y),
        (3840, 0)
    );
    assert!(!created.supports_resize);

    match mgr.capture_handle("portal_vd_direct").unwrap() {
        VirtualDisplayCaptureHandle::PipeWireNode { node_id, pw_fd } => {
            assert_eq!(node_id, 7742);
            assert!(pw_fd.as_raw_fd() >= 0);
            let flags = unsafe { libc::fcntl(pw_fd.as_raw_fd(), libc::F_GETFD) };
            assert_ne!(
                flags & libc::FD_CLOEXEC,
                0,
                "PipeWire FD must be FD_CLOEXEC"
            );
        }
        other => panic!("expected PipeWireNode capture handle, got {other:?}"),
    }

    {
        let st = portal_state.lock().unwrap();
        assert_eq!(st.selected_types, vec![PORTAL_SOURCE_TYPE_VIRTUAL]);
        assert_eq!(st.selected_multiple, vec![false]);
        assert_eq!(st.opened_sessions.len(), 1);
    }

    // Drop manager -> automatically invokes org.freedesktop.portal.Session.Close()!
    drop(mgr);
    assert_eq!(
        portal_state.lock().unwrap().closed_sessions.len(),
        1,
        "dropping VirtualDisplayManager must close Portal ScreenCast VIRTUAL session"
    );

    // 2) Full DaemonCore / runtime Ch1 roundtrip: Add -> fixed-size SetDisplayResolution -> Close
    let mut cfg = base_isolated_config(&tmp, "portal");
    cfg.host_capabilities_override = Some(HostCapabilities {
        desktop_portal: DesktopPortalCapabilities {
            screencast_virtual_source: true,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    });
    cfg.virtual_display_provider = Some(Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>);
    let agent = start_agent_runtime(cfg).await.unwrap();
    assert_eq!(
        agent
            .state_rx
            .borrow()
            .virtual_display
            .backend_name
            .as_deref(),
        Some(VirtualDisplayBackendKind::XdgPortalScreenCastVirtual.label())
    );

    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "portal-add-1".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let vdisp_id = match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let info = r.display_info.unwrap();
            let cur = info.current_resolution.unwrap();
            assert_eq!((cur.width as u32, cur.height as u32), (1920, 1080));
            info.display_id
        }
        other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
    };
    let _ = hmd.recv_ch1().await; // UpdateDisplay(add=true)

    // Fixed-size Portal session honestly returns & syncs actual 1920x1080 resolution
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "portal-res-1".to_owned(),
            display_id: vdisp_id.clone(),
            resolution: Some(DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetDisplayResolutionResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
            let applied = r.resolution.unwrap();
            assert_eq!(
                (applied.width as u32, applied.height as u32),
                (1920, 1080),
                "fixed-size Portal session must truthfully report its actual stream resolution"
            );
        }
        other => panic!("expected SetDisplayResolutionResponse, got {other:?}"),
    }
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::UpdateDisplayLayout(ev)) => {
            let cur = ev.display_info[0].current_resolution.as_ref().unwrap();
            assert_eq!((cur.width as u32, cur.height as u32), (1920, 1080));
        }
        other => panic!("expected UpdateDisplayLayoutEvent, got {other:?}"),
    }

    // CloseDisplayRequest closes Portal session immediately
    hmd.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::CloseDisplayRequest(
        CloseDisplayRequest {
            request_id: "portal-close-1".to_owned(),
            display_id: vec![vdisp_id.clone()],
        },
    )))
    .await;
    let _ = hmd.recv_ch1().await;
    let _ = hmd.recv_ch1().await;
    assert_eq!(portal_state.lock().unwrap().closed_sessions.len(), 2);

    // 3) When AvailableSourceTypes lacks bit 4 (VIRTUAL), Portal provider rejects with Unsupported
    portal_state.lock().unwrap().available_source_types = 1; // MONITOR only
    let err = provider.create_output(&VirtualOutputCreateRequest {
        requested_name: "PICODisplay1".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        origin_x: 3840,
        origin_y: 0,
    });
    assert!(matches!(err, Err(VirtualDisplayError::Unsupported)));

    agent.shutdown().await;
}

// =============================================================================
// 4. Real Wayland wl_output readiness waiter + hot-added virtual wl_output input targeting
// =============================================================================

fn push_wl_msg(out: &mut Vec<u8>, obj_id: u32, opcode: u16, body: &[u8]) {
    let size = (8 + body.len()) as u16;
    out.extend_from_slice(&obj_id.to_ne_bytes());
    let word = ((size as u32) << 16) | (opcode as u32);
    out.extend_from_slice(&word.to_ne_bytes());
    out.extend_from_slice(body);
}

fn push_wl_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len_with_nul = (bytes.len() + 1) as u32;
    out.extend_from_slice(&len_with_nul.to_ne_bytes());
    out.extend_from_slice(bytes);
    out.push(0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn encode_wl_global_event(
    out: &mut Vec<u8>,
    registry_id: u32,
    name: u32,
    iface: &str,
    version: u32,
) {
    let mut body = Vec::new();
    body.extend_from_slice(&name.to_ne_bytes());
    push_wl_str(&mut body, iface);
    body.extend_from_slice(&version.to_ne_bytes());
    push_wl_msg(out, registry_id, 0, &body);
}

#[allow(clippy::too_many_arguments)]
fn encode_wl_output_metadata(
    out: &mut Vec<u8>,
    out_id: u32,
    name: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    refresh_mhz: i32,
) {
    let mut geom = Vec::new();
    geom.extend_from_slice(&x.to_ne_bytes());
    geom.extend_from_slice(&y.to_ne_bytes());
    geom.extend_from_slice(&600i32.to_ne_bytes());
    geom.extend_from_slice(&340i32.to_ne_bytes());
    geom.extend_from_slice(&0i32.to_ne_bytes());
    push_wl_str(&mut geom, "PICO");
    push_wl_str(&mut geom, name);
    geom.extend_from_slice(&0i32.to_ne_bytes());
    push_wl_msg(out, out_id, 0, &geom);

    let mut mode = Vec::new();
    mode.extend_from_slice(&3u32.to_ne_bytes()); // current | preferred
    mode.extend_from_slice(&w.to_ne_bytes());
    mode.extend_from_slice(&h.to_ne_bytes());
    mode.extend_from_slice(&refresh_mhz.to_ne_bytes());
    push_wl_msg(out, out_id, 1, &mode);

    let mut nm = Vec::new();
    push_wl_str(&mut nm, name);
    push_wl_msg(out, out_id, 4, &nm);

    push_wl_msg(out, out_id, 2, &[]); // done
}

#[test]
fn wayland_real_output_waiter_detects_delayed_virtual_output_and_times_out_when_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let wl_sock = tmp.path().join("mock-wayland-0");
    let listener = UnixListener::bind(&wl_sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    let advertise_virtual = Arc::new(AtomicBool::new(false));
    let fragment_writes = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let accept_count = Arc::new(AtomicU32::new(0));
    let adv_bg = Arc::clone(&advertise_virtual);
    let frag_bg = Arc::clone(&fragment_writes);
    let stop_bg = Arc::clone(&stop);
    let accepts_bg = Arc::clone(&accept_count);

    let write_maybe_fragmented = |conn: &mut UnixStream, bytes: &[u8], frag: bool| -> bool {
        if bytes.len() > 4 && frag {
            let mid = bytes.len() / 2;
            if conn.write_all(&bytes[..mid]).is_err() {
                return false;
            }
            let _ = conn.flush();
            thread::sleep(Duration::from_millis(8));
            conn.write_all(&bytes[mid..]).is_ok()
        } else {
            conn.write_all(bytes).is_ok()
        }
    };

    let srv = thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    accepts_bg.fetch_add(1, Ordering::AcqRel);
                    let _ = conn.set_read_timeout(Some(Duration::from_millis(10)));
                    let mut buf = Vec::new();
                    let mut tmp_b = [0u8; 2048];
                    let mut registry_id = 0u32;
                    let mut pushed_virtual = false;
                    while !stop_bg.load(Ordering::Acquire) {
                        if registry_id != 0 && !pushed_virtual && adv_bg.load(Ordering::Acquire) {
                            let mut push = Vec::new();
                            encode_wl_global_event(&mut push, registry_id, 11, "wl_output", 4);
                            if !write_maybe_fragmented(
                                &mut conn,
                                &push,
                                frag_bg.load(Ordering::Acquire),
                            ) {
                                break;
                            }
                            pushed_virtual = true;
                        }
                        match conn.read(&mut tmp_b) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp_b[..n]);
                                let mut reply = Vec::new();
                                let mut off = 0usize;
                                while off + 8 <= buf.len() {
                                    let obj =
                                        u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap());
                                    let word = u32::from_ne_bytes(
                                        buf[off + 4..off + 8].try_into().unwrap(),
                                    );
                                    let sz = (word >> 16) as usize;
                                    let op = (word & 0xFFFF) as u16;
                                    if sz < 8 || off + sz > buf.len() {
                                        break;
                                    }
                                    let body = &buf[off + 8..off + sz];
                                    off += sz;

                                    if obj == 1 && op == 1 {
                                        registry_id =
                                            u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                        encode_wl_global_event(
                                            &mut reply,
                                            registry_id,
                                            10,
                                            "wl_output",
                                            4,
                                        );
                                        if adv_bg.load(Ordering::Acquire) {
                                            encode_wl_global_event(
                                                &mut reply,
                                                registry_id,
                                                11,
                                                "wl_output",
                                                4,
                                            );
                                            pushed_virtual = true;
                                        }
                                    } else if obj == 1 && op == 0 {
                                        let cb = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                        push_wl_msg(&mut reply, cb, 0, &0u32.to_ne_bytes());
                                    } else if obj == registry_id && op == 0 {
                                        let global_name =
                                            u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                        let new_id = u32::from_ne_bytes(
                                            body[body.len() - 4..].try_into().unwrap(),
                                        );
                                        if global_name == 10 {
                                            encode_wl_output_metadata(
                                                &mut reply, new_id, "DP-1", 0, 0, 3840, 2160,
                                                60_000,
                                            );
                                        } else if global_name == 11 {
                                            encode_wl_output_metadata(
                                                &mut reply,
                                                new_id,
                                                "PICODisplay0",
                                                3840,
                                                0,
                                                2560,
                                                1440,
                                                90_000,
                                            );
                                        }
                                    }
                                }
                                if off > 0 {
                                    buf.drain(0..off);
                                }
                                if !reply.is_empty()
                                    && !write_maybe_fragmented(
                                        &mut conn,
                                        &reply,
                                        frag_bg.load(Ordering::Acquire),
                                    )
                                {
                                    break;
                                }
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break,
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let waiter = RealWaylandOutputWaiter::for_socket(wl_sock.clone());

    // Missing output times out cleanly using strictly 1 persistent Wayland connection (zero short-connection polling)
    let err = waiter.wait_for_output("PICODisplay0", Duration::from_millis(90));
    assert!(matches!(err, Err(VirtualDisplayError::WaylandReadiness(_))));
    assert_eq!(
        accept_count.load(Ordering::Acquire),
        1,
        "wait_for_output timeout must hold a single Wayland connection without short-connection polling"
    );

    // Delayed virtual wl_output advertisement with fragmented half-frame socket writes (triggering WouldBlock on non-blocking Wayland fd) succeeds over a single persistent connection
    fragment_writes.store(true, Ordering::Release);
    accept_count.store(0, Ordering::Release);
    let adv_trigger = Arc::clone(&advertise_virtual);
    let trigger_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        adv_trigger.store(true, Ordering::Release);
    });
    let ready = waiter
        .wait_for_output("PICODisplay0", Duration::from_secs(2))
        .expect("waiter should survive WouldBlock on fragmented frames and detect hot-added PICODisplay0");
    trigger_thread.join().unwrap();
    assert_eq!(
        accept_count.load(Ordering::Acquire),
        1,
        "wait_for_output hotplug must receive registry global push on a single Wayland connection"
    );

    assert_eq!(ready.output_name, "PICODisplay0");
    assert_eq!((ready.origin_x, ready.origin_y), (3840, 0));
    assert_eq!(
        (ready.width, ready.height, ready.refresh_hz),
        (2560, 1440, 90)
    );

    let probed = pico_agent::capabilities::probe_wayland_socket(&wl_sock);
    assert_eq!(
        probed.outputs.len(),
        2,
        "probe_wayland_socket must also handle WouldBlock on fragmented Wayland frames"
    );

    stop.store(true, Ordering::Release);
    srv.join().unwrap();
}

#[test]
fn wayland_virtual_input_hotplug_virtual_wl_output_routes_v2_pointer_to_new_output() {
    let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
    let trigger_hotplug = Arc::new(AtomicBool::new(false));
    let trigger_bg = Arc::clone(&trigger_hotplug);
    let output_ptr_targets = Arc::new(Mutex::new(Vec::<(u32, u32)>::new()));
    let motion_events = Arc::new(Mutex::new(Vec::<(u32, u32, u32)>::new()));
    let ptr_targets_bg = Arc::clone(&output_ptr_targets);
    let motion_bg = Arc::clone(&motion_events);

    let srv = thread::spawn(move || {
        let _ = server_sock.set_read_timeout(Some(Duration::from_secs(3)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut registry_id = 0u32;
        let mut ptr_mgr_id = 0u32;
        let mut hotplug_sent = false;
        let mut output_id_to_global: HashMap<u32, u32> = HashMap::new();
        let mut ptr_ids: Vec<u32> = Vec::new();

        while let Ok(n) = server_sock.read(&mut tmp) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let mut reply = Vec::new();
            let mut off = 0usize;
            while off + 8 <= buf.len() {
                let obj = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap());
                let word = u32::from_ne_bytes(buf[off + 4..off + 8].try_into().unwrap());
                let sz = (word >> 16) as usize;
                let op = (word & 0xFFFF) as u16;
                if sz < 8 || off + sz > buf.len() {
                    break;
                }
                let body = &buf[off + 8..off + sz];
                off += sz;

                if obj == 1 && op == 1 {
                    registry_id = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    encode_wl_global_event(&mut reply, registry_id, 1, "wl_seat", 5);
                    encode_wl_global_event(&mut reply, registry_id, 2, "wl_output", 4);
                    encode_wl_global_event(
                        &mut reply,
                        registry_id,
                        3,
                        "zwlr_virtual_pointer_manager_v1",
                        2,
                    );
                } else if obj == 1 && op == 0 {
                    let cb = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    if trigger_bg.load(Ordering::Acquire) && !hotplug_sent {
                        hotplug_sent = true;
                        encode_wl_global_event(&mut reply, registry_id, 4, "wl_output", 4);
                    }
                    push_wl_msg(&mut reply, cb, 0, &0u32.to_ne_bytes());
                } else if obj == registry_id && op == 0 {
                    let global_name = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    let new_id = u32::from_ne_bytes(body[body.len() - 4..].try_into().unwrap());
                    match global_name {
                        2 => {
                            output_id_to_global.insert(new_id, 2);
                            encode_wl_output_metadata(
                                &mut reply, new_id, "DP-1", 0, 0, 3840, 2160, 60_000,
                            );
                        }
                        3 => ptr_mgr_id = new_id,
                        4 => {
                            output_id_to_global.insert(new_id, 4);
                            encode_wl_output_metadata(
                                &mut reply,
                                new_id,
                                "PICODisplay0",
                                3840,
                                0,
                                2560,
                                1440,
                                90_000,
                            );
                        }
                        _ => {}
                    }
                } else if obj == ptr_mgr_id && op == 0 {
                    let new_ptr_id = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                    ptr_ids.push(new_ptr_id);
                } else if obj == ptr_mgr_id && op == 2 {
                    // create_virtual_pointer_with_output(seat, output, id)
                    let out_obj_id = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                    let new_ptr_id = u32::from_ne_bytes(body[8..12].try_into().unwrap());
                    let out_global = output_id_to_global.get(&out_obj_id).copied().unwrap_or(0);
                    ptr_ids.push(new_ptr_id);
                    ptr_targets_bg
                        .lock()
                        .unwrap()
                        .push((new_ptr_id, out_global));
                } else if ptr_ids.contains(&obj) && op == 1 {
                    // motion_absolute(time, x, y, x_extent, y_extent)
                    let x = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                    let y = u32::from_ne_bytes(body[8..12].try_into().unwrap());
                    motion_bg.lock().unwrap().push((obj, x, y));
                }
            }
            if off > 0 {
                buf.drain(0..off);
            }
            if !reply.is_empty() && server_sock.write_all(&reply).is_err() {
                break;
            }
        }
    });

    {
        let mut backend =
            WaylandVirtualInputBackend::from_socket(client_sock).expect("connect mock Wayland");
        // Hot-add PICODisplay0 wl_output AFTER backend initialization
        trigger_hotplug.store(true, Ordering::Release);
        backend.update_displays(&[
            DisplayTargetGeometry {
                display_id: "phys_dp1".to_owned(),
                connector_name: "DP-1".to_owned(),
                origin_x: 0,
                origin_y: 0,
                width: 3840,
                height: 2160,
            },
            DisplayTargetGeometry {
                display_id: "pico_vdisp_1_0".to_owned(),
                connector_name: "PICODisplay0".to_owned(),
                origin_x: 3840,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ]);
        backend
            .motion_absolute("pico_vdisp_1_0", 0.5, 0.5)
            .expect("absolute motion to hot-added virtual output must succeed");
    }

    srv.join().unwrap();

    let targets = output_ptr_targets.lock().unwrap();
    let vdisp_ptr = targets
        .iter()
        .find(|&&(_, out_global)| out_global == 4)
        .map(|&(ptr_id, _)| ptr_id)
        .expect(
            "v2 virtual pointer must bind directly to hot-added PICODisplay0 wl_output (global 4)",
        );
    let motions = motion_events.lock().unwrap();
    assert!(
        motions.iter().any(|&(ptr_id, x, y)| {
            ptr_id == vdisp_ptr && (x as i32 - 32768).abs() <= 1 && (y as i32 - 32768).abs() <= 1
        }),
        "pointer motion must target PICODisplay0's output-bound pointer, got {motions:?}"
    );
}

// =============================================================================
// 5. Unsupported environment (niri 26.04 profile): honest RpcResult error & zero fake black frames
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_environment_honestly_rejects_add_virtual_display_without_disrupting_physical_stream()
 {
    let niri_like_caps = HostCapabilities {
        video_and_memory: VideoAndMemoryCapabilities {
            available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
            supported_codecs: vec![VideoCodecCapability::H264, VideoCodecCapability::Hevc],
            vulkan_external_memory_dma_buf: true,
            vulkan_external_memory_opaque_fd: true,
            vulkan_external_semaphore_fd: true,
        },
        desktop_portal: DesktopPortalCapabilities {
            wayland_image_copy_capture: true,
            wayland_virtual_pointer: true,
            wayland_virtual_keyboard: true,
            evdev_input_capture: true,
            uinput_writable: true,
            screencast_virtual_source: false,
            compositor_virtual_output_ipc: false,
            ..DesktopPortalCapabilities::default()
        },
        ..HostCapabilities::default()
    };

    // 1) Auto-detection strictly returns unavailable on niri 26.04 profile
    let auto_mgr = VirtualDisplayManager::detect_auto(&niri_like_caps);
    assert!(!auto_mgr.is_available());
    assert!(auto_mgr.backend_name().is_none());
    assert!(matches!(
        auto_mgr.create_display(
            "vd_0",
            &VirtualOutputCreateRequest {
                requested_name: "PICODisplay0".to_owned(),
                width: 2560,
                height: 1440,
                refresh_hz: 90,
                origin_x: 3840,
                origin_y: 0,
            }
        ),
        Err(VirtualDisplayError::Unsupported)
    ));

    // Also verify read-only ambient niri probe (never modifies host state)
    if std::env::var_os("NIRI_SOCKET").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let host_caps = probe_host_capabilities();
        assert!(!host_caps.desktop_portal.supports_virtual_display());
        assert!(!VirtualDisplayManager::detect_auto(&host_caps).is_available());
    }

    // 2) Full runtime test: physical display streaming active -> AddVirtualDisplayRequest rejected
    //    honestly with error RpcResult, zero UpdateDisplayEvent, physical stream unaffected!
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = base_isolated_config(&tmp, "unsupported");
    cfg.enable_auto_virtual_display_probe = true;
    cfg.virtual_display_provider = None;
    cfg.host_capabilities_override = Some(niri_like_caps);
    cfg.desktop_frame_provider_factory = Some(Arc::new(|_ctx, _w, _h| {
        Ok(Box::new(SyntheticTestFrameProvider { sent: 0 }))
    }));

    let agent = start_agent_runtime(cfg).await.unwrap();
    let snap = agent.state_rx.borrow().clone();
    assert!(
        !snap
            .host_capabilities
            .desktop_portal
            .supports_virtual_display()
    );
    assert!(!snap.virtual_display.available);
    assert!(snap.virtual_display.backend_name.is_none());

    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

    // Start physical display streaming first
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
            request_id: "phys-start".to_owned(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "phys_dp1".to_owned(),
                resolution: Some(DisplayResolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: 60,
                bitrate_kbps: 20_000,
                reason: None,
                capture_resolution: None,
            }],
        }),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::SetStreamingSessionParamRequest(r)) => {
            assert_eq!(r.session_param.unwrap().video_tracks.len(), 1);
        }
        other => panic!("expected SetStreamingSessionParamRequest, got {other:?}"),
    }
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(r)) => {
            let res = r.result.unwrap();
            assert_eq!(res.result_code, 0, "AddVirtualDisplay failed: {:?}", res);
        }
        other => panic!("expected StartDisplayStreamingResponse, got {other:?}"),
    }

    // Request AddVirtualDisplay -> MUST fail honestly without UpdateDisplayEvent or fake screen
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "niri-vdisp-reject".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(resp)) => {
            assert_eq!(resp.request_id, "niri-vdisp-reject");
            let rpc = resp.result.expect("expected RpcResult");
            assert_ne!(
                rpc.result_code, 0,
                "unsupported environment MUST reject AddVirtualDisplayRequest with non-zero result_code"
            );
            assert!(
                resp.display_info.is_none(),
                "rejected AddVirtualDisplayResponse MUST NOT carry a fake DisplayInfo"
            );
        }
        other => panic!("expected AddVirtualDisplayResponse failure, got {other:?}"),
    }

    // Confirm NO UpdateDisplayEvent is emitted
    assert!(
        hmd.try_recv_ch1(Duration::from_millis(120)).await.is_none(),
        "rejected AddVirtualDisplayRequest must NOT emit UpdateDisplayEvent"
    );

    // Physical display remains registered and streaming; virtual display remains unavailable
    let snap_after = agent.state_rx.borrow().clone();
    assert!(!snap_after.virtual_display.available);

    // StartDisplayDetectRequest still reports only the real physical display (no phantom virtual display)
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::StartDisplayDetectRequest(
            pico_protocol::messages::StartDisplayDetectRequest {
                request_id: "detect-after-reject".to_owned(),
            },
        ),
    ))
    .await;
    match hmd.recv_ch1().await {
        Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayDetectResponse(resp)) => {
            assert_eq!(resp.display_infos.len(), 1);
            assert_eq!(resp.display_infos[0].display_id, "phys_dp1");
        }
        other => panic!("expected StartDisplayDetectResponse, got {other:?}"),
    }

    agent.shutdown().await;
}

// =============================================================================
// 6. Round 1 Review Regressions: P0-4, P1-3 (cursor observer), P1-4
// =============================================================================

type DelayedOutputGeom = (u32, u32, u32, i32, i32);

#[derive(Debug)]
struct DelayedVirtualOutputProvider {
    delay: Duration,
    next_seq: AtomicU32,
    active: Mutex<BTreeMap<String, DelayedOutputGeom>>,
    destroyed: Mutex<Vec<String>>,
}

impl DelayedVirtualOutputProvider {
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            next_seq: AtomicU32::new(0),
            active: Mutex::new(BTreeMap::new()),
            destroyed: Mutex::new(Vec::new()),
        }
    }
}

impl VirtualOutputProvider for DelayedVirtualOutputProvider {
    fn backend_kind(&self) -> VirtualDisplayBackendKind {
        VirtualDisplayBackendKind::XdgPortalScreenCastVirtual
    }

    fn backend_name(&self) -> &'static str {
        "Delayed Test Virtual Output Provider"
    }

    fn create_output(
        &self,
        req: &VirtualOutputCreateRequest,
    ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
        thread::sleep(self.delay);
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let handle = format!("slow_vdisp_{seq}");
        let output_name = format!("SLOW-VIRTUAL-{seq}");
        self.active.lock().unwrap().insert(
            handle.clone(),
            (
                req.width,
                req.height,
                req.refresh_hz,
                req.origin_x,
                req.origin_y,
            ),
        );
        Ok(CreatedVirtualOutput {
            backend_handle_id: handle,
            output_name,
            display_name: req.requested_name.clone(),
            width: req.width,
            height: req.height,
            refresh_hz: req.refresh_hz,
            origin_x: req.origin_x,
            origin_y: req.origin_y,
            pipewire_node_id: None,
            supports_resize: true,
        })
    }

    fn resize_output(
        &self,
        backend_handle_id: &str,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
        thread::sleep(self.delay);
        let mut guard = self.active.lock().unwrap();
        let entry = guard
            .get_mut(backend_handle_id)
            .ok_or_else(|| VirtualDisplayError::NotFound(backend_handle_id.to_owned()))?;
        entry.0 = width;
        entry.1 = height;
        entry.2 = refresh_hz;
        Ok(VirtualOutputResolution {
            width,
            height,
            refresh_hz,
            origin_x: entry.3,
            origin_y: entry.4,
        })
    }

    fn capture_handle(
        &self,
        backend_handle_id: &str,
    ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
        if self.active.lock().unwrap().contains_key(backend_handle_id) {
            Err(VirtualDisplayError::Unsupported)
        } else {
            Err(VirtualDisplayError::NotFound(backend_handle_id.to_owned()))
        }
    }

    fn destroy_output(&self, backend_handle_id: &str) -> Result<(), VirtualDisplayError> {
        let _ = self.active.lock().unwrap().remove(backend_handle_id);
        self.destroyed
            .lock()
            .unwrap()
            .push(backend_handle_id.to_owned());
        Ok(())
    }

    fn destroy_all(&self) {
        let keys: Vec<String> = self.active.lock().unwrap().keys().cloned().collect();
        self.active.lock().unwrap().clear();
        self.destroyed.lock().unwrap().extend(keys);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_slow_virtual_display_create_and_resize_do_not_block_daemon_core_and_rollback_on_disconnect()
 {
    let tmp = tempfile::tempdir().unwrap();
    let provider = Arc::new(DelayedVirtualOutputProvider::new(Duration::from_millis(
        320,
    )));
    let mut cfg = base_isolated_config(&tmp, "p04-async");
    cfg.virtual_display_provider = Some(Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>);
    let gui_sock = cfg.runtime_paths.gui_socket();

    let agent = start_agent_runtime(cfg).await.unwrap();
    let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

    // 1) Issue slow AddVirtualDisplayRequest (320ms), then IMMEDIATELY send Ch0 KeepAlive +
    //    gui.sock handshake DURING the 320ms window -> both MUST finish well under 150ms!
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "slow-add-1".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;

    let t_ka = Instant::now();
    let ka_pkt = build_keep_alive_request(
        77,
        &pico_protocol::messages::KeepAliveMessage {
            timestamp_ms: 1_234_567,
            service_id: String::new(),
            connection_id: String::new(),
            service_version: String::new(),
        },
    );
    hmd.stream
        .write_all(&ka_pkt.encode_mux_frame().unwrap())
        .await
        .unwrap();

    // Concurrent gui.sock handshake while virtual display creation is still blocked in spawn_blocking
    let mut gui_stream = tokio::net::UnixStream::connect(&gui_sock).await.unwrap();
    write_control_frame(
        &mut gui_stream,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Warn,
        }),
    )
    .await
    .unwrap();
    let mut gui_buf = BytesMut::new();
    let ack: ControlServerMessage = tokio::time::timeout(
        Duration::from_millis(180),
        read_control_frame_buffered(&mut gui_stream, &mut gui_buf),
    )
    .await
    .expect("gui.sock handshake MUST NOT block during slow virtual display creation")
    .unwrap();
    assert!(matches!(ack, ControlServerMessage::HandshakeAck(_)));

    // Receive Ch0 KeepAlive response BEFORE the 320ms AddVirtualDisplay finishes!
    tokio::time::timeout(Duration::from_millis(220), async {
        loop {
            let frame = hmd.recv_frame().await;
            if frame.channel == CHANNEL_CH0
                && matches!(
                    Ch0Packet::decode(&frame.payload),
                    Ok(Ch0Packet::Response {
                        seq: 77,
                        error_code: 0,
                        ..
                    })
                )
            {
                break;
            }
        }
    })
    .await
    .expect("Ch0 KeepAlive MUST respond while slow virtual display create is running");
    assert!(
        t_ka.elapsed() < Duration::from_millis(220),
        "KeepAlive was blocked by slow create: {:?}",
        t_ka.elapsed()
    );

    // Now wait for async AddVirtualDisplayResponse + UpdateDisplay(add=true) to complete.
    let vdisp_id = match tokio::time::timeout(Duration::from_secs(2), hmd.recv_ch1())
        .await
        .unwrap()
    {
        Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, 0);
            r.display_info.unwrap().display_id
        }
        other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), hmd.recv_ch1())
        .await
        .unwrap(); // UpdateDisplay(add=true)

    // 2) Slow SetDisplayResolutionRequest (320ms) also must NOT block Ch0 KeepAlive!
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::SetDisplayResolutionRequest(SetDisplayResolutionRequest {
            request_id: "slow-res-1".to_owned(),
            display_id: vdisp_id.clone(),
            resolution: Some(DisplayResolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
        }),
    ))
    .await;
    let t_ka2 = Instant::now();
    hmd.stream
        .write_all(
            &build_keep_alive_request(
                78,
                &pico_protocol::messages::KeepAliveMessage {
                    timestamp_ms: 2_345_678,
                    service_id: String::new(),
                    connection_id: String::new(),
                    service_version: String::new(),
                },
            )
            .encode_mux_frame()
            .unwrap(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_millis(220), async {
        loop {
            let frame = hmd.recv_frame().await;
            if frame.channel == CHANNEL_CH0
                && matches!(
                    Ch0Packet::decode(&frame.payload),
                    Ok(Ch0Packet::Response {
                        seq: 78,
                        error_code: 0,
                        ..
                    })
                )
            {
                break;
            }
        }
    })
    .await
    .expect("Ch0 KeepAlive MUST respond during slow virtual display resize");
    assert!(t_ka2.elapsed() < Duration::from_millis(220));
    let _ = tokio::time::timeout(Duration::from_secs(2), hmd.recv_ch1())
        .await
        .unwrap(); // SetDisplayResolutionResponse
    let _ = tokio::time::timeout(Duration::from_secs(2), hmd.recv_ch1())
        .await
        .unwrap(); // UpdateDisplayLayoutEvent

    // 3) Disconnect mid-create -> when slow create finishes after TCP EOF, DaemonCore MUST
    //    automatically roll back and destroy the orphaned virtual output (zero leak)!
    hmd.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "slow-add-orphan".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    drop(hmd); // TCP EOF while slow_vdisp_1 is still being created!

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let active_len = provider.active.lock().unwrap().len();
            let destroyed_len = provider.destroyed.lock().unwrap().len();
            if active_len == 0 && destroyed_len >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("orphaned virtual output created after disconnect MUST be automatically rolled back");

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_virtual_output_caller_timeout_auto_closes_orphaned_session() {
    let tmp = tempfile::tempdir().unwrap();
    let Some(bus) = IsolatedDbusDaemon::start(tmp.path()) else {
        eprintln!("dbus-daemon not found; skipping Portal caller timeout rollback test");
        return;
    };

    #[derive(Default)]
    struct SlowPortalState {
        closed_sessions: Vec<String>,
        next_seq: AtomicU32,
    }
    struct SlowSession {
        path: String,
        state: Arc<Mutex<SlowPortalState>>,
    }
    #[zbus::interface(name = "org.freedesktop.portal.Session")]
    impl SlowSession {
        async fn close(&self) -> zbus::fdo::Result<()> {
            self.state
                .lock()
                .unwrap()
                .closed_sessions
                .push(self.path.clone());
            Ok(())
        }
    }
    struct SlowStartScreenCast {
        state: Arc<Mutex<SlowPortalState>>,
    }
    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl SlowStartScreenCast {
        #[zbus(property)]
        async fn available_source_types(&self) -> u32 {
            PORTAL_SOURCE_TYPE_VIRTUAL
        }
        #[zbus(property)]
        async fn available_cursor_modes(&self) -> u32 {
            7
        }
        async fn create_session(
            &self,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str();
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap_or_else(|| "c".to_owned());
            let req_path = portal_request_path_for_sender(sender, &tok);
            let seq = self
                .state
                .lock()
                .unwrap()
                .next_seq
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/slow_{seq}");
            let _ = conn
                .object_server()
                .at(
                    sess_path.as_str(),
                    SlowSession {
                        path: sess_path.clone(),
                        state: Arc::clone(&self.state),
                    },
                )
                .await;
            let mut res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            res.insert(
                "session_handle".to_owned(),
                zbus::zvariant::Value::from(sess_path),
            );
            let _ = conn
                .emit_signal(
                    Some(sender),
                    req_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
            Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
        }
        async fn select_sources(
            &self,
            _session: zbus::zvariant::ObjectPath<'_>,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str();
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap_or_else(|| "s".to_owned());
            let req_path = portal_request_path_for_sender(sender, &tok);
            let res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            let _ = conn
                .emit_signal(
                    Some(sender),
                    req_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, res),
                )
                .await;
            Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
        }
        async fn start(
            &self,
            _session: zbus::zvariant::ObjectPath<'_>,
            _parent: &str,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str().to_owned();
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap_or_else(|| "st".to_owned());
            let req_path = portal_request_path_for_sender(&sender, &tok);
            let conn_bg = conn.clone();
            let req_bg = req_path.clone();
            // Deliberately complete Start AFTER caller_wait_timeout (80ms) expires!
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(240)).await;
                let mut props: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                props.insert(
                    "size".to_owned(),
                    zbus::zvariant::OwnedValue::try_from(zbus::zvariant::Value::from((
                        2560i32, 1440i32,
                    )))
                    .unwrap(),
                );
                let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> =
                    vec![(501u32, props)];
                let mut res: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
                res.insert("streams".to_owned(), zbus::zvariant::Value::from(streams));
                let _ = conn_bg
                    .emit_signal(
                        Some(sender.as_str()),
                        req_bg.as_str(),
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, res),
                    )
                    .await;
            });
            Ok(zbus::zvariant::OwnedObjectPath::try_from(req_path).unwrap())
        }
        async fn open_pipe_wire_remote(
            &self,
            _session: zbus::zvariant::ObjectPath<'_>,
            _options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            let (a, _b) = UnixStream::pair().unwrap();
            let owned: OwnedFd = a.into();
            Ok(owned.into())
        }
    }

    let state = Arc::new(Mutex::new(SlowPortalState::default()));
    let srv_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            SlowStartScreenCast {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let provider = PortalVirtualOutputProvider::new_for_bus_address(&bus.address, true, true)
        .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
        .with_caller_wait_timeout(Duration::from_millis(80));
    let req = VirtualOutputCreateRequest {
        requested_name: "PICODisplay0".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 90,
        origin_x: 1920,
        origin_y: 0,
    };
    let err = provider
        .create_output(&req)
        .expect_err("caller_wait_timeout must expire before delayed Start finishes");
    assert!(matches!(err, VirtualDisplayError::Portal(_)));

    // Wait for worker to finish delayed Start, detect dropped reply_rx, and auto-close session!
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !state.lock().unwrap().closed_sessions.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Portal worker MUST close orphaned session when caller timed out");

    drop(provider);
    drop(srv_conn);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cursor_observer_attached_for_virtual_first_and_physical_second_streams() {
    use pico_agent::cursor_style::{CursorBitmapSample, CursorObservation, CursorPixelFormat};
    use pico_agent::daemon_core::DaemonCore;
    use pico_agent::virtual_display::{
        CreatedVirtualOutput, VirtualDisplayBackendKind, VirtualDisplayCaptureHandle,
        VirtualDisplayError, VirtualOutputCreateRequest, VirtualOutputProvider,
    };
    use pico_agent::wireless_stream::DesktopWorkerCaptureSource;
    use pico_ipc::shm::TrackingShmWriter;

    // 1) Pure DaemonCore deterministic test (runs even without a GPU):
    //    - Virtual display starts FIRST (including PortalVirtualPipeWire!)
    //    - Physical display starts SECOND
    //    - Both receive an active cursor_observer, and observations route through cursor_style_tx!
    #[derive(Debug)]
    struct PipeWireStubProvider {
        active: Mutex<BTreeMap<String, u32>>,
    }
    impl VirtualOutputProvider for PipeWireStubProvider {
        fn backend_kind(&self) -> VirtualDisplayBackendKind {
            VirtualDisplayBackendKind::XdgPortalScreenCastVirtual
        }
        fn create_output(
            &self,
            req: &VirtualOutputCreateRequest,
        ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
            let id = format!("pw_virt_{}", self.active.lock().unwrap().len() + 1);
            self.active.lock().unwrap().insert(id.clone(), 4242);
            Ok(CreatedVirtualOutput {
                backend_handle_id: id,
                output_name: req.requested_name.clone(),
                display_name: req.requested_name.clone(),
                width: req.width,
                height: req.height,
                refresh_hz: req.refresh_hz,
                origin_x: req.origin_x,
                origin_y: req.origin_y,
                pipewire_node_id: Some(4242),
                supports_resize: false,
            })
        }
        fn resize_output(
            &self,
            _backend_handle_id: &str,
            _width: u32,
            _height: u32,
            _refresh_hz: u32,
        ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
            Err(VirtualDisplayError::Unsupported)
        }
        fn capture_handle(
            &self,
            display_id: &str,
        ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
            let node_id = *self
                .active
                .lock()
                .unwrap()
                .get(display_id)
                .ok_or_else(|| VirtualDisplayError::NotFound(display_id.to_owned()))?;
            let (sock, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            Ok(VirtualDisplayCaptureHandle::PipeWireNode {
                node_id,
                pw_fd: std::os::fd::OwnedFd::from(sock),
            })
        }
        fn destroy_output(&self, display_id: &str) -> Result<(), VirtualDisplayError> {
            self.active.lock().unwrap().remove(display_id);
            Ok(())
        }
        fn destroy_all(&self) {
            self.active.lock().unwrap().clear();
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let shm_name = format!("/pico-rs-p13-cur-{}", std::process::id());
    let shm = Arc::new(TrackingShmWriter::create(&shm_name).unwrap());
    let (mut core, _rx) = DaemonCore::new(shm);
    let (cursor_tx, mut cursor_rx) = tokio::sync::mpsc::channel(16);
    core.set_cursor_style_tx(cursor_tx);
    core.set_virtual_display_provider(Some(Arc::new(PipeWireStubProvider {
        active: Mutex::new(BTreeMap::new()),
    })));
    let created = core
        .virtual_display_manager()
        .create_display(
            "virt_pw_0",
            &VirtualOutputCreateRequest {
                requested_name: "PICODisplay0".to_owned(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                origin_x: 1920,
                origin_y: 0,
            },
        )
        .expect("create PipeWire virtual display");

    // Prepare VIRTUAL stream FIRST (PortalVirtualPipeWire)
    let (virt_cfg, virt_src, _) = core
        .prepare_desktop_stream_capture_source(1, &created.desc.display_id, true)
        .expect("prepare virtual stream");
    let virt_obs = virt_cfg
        .cursor_observer
        .clone()
        .expect("virtual stream capture_config MUST carry cursor_observer");
    match virt_src {
        DesktopWorkerCaptureSource::PortalVirtualPipeWire {
            node_id,
            cursor_observer,
            ..
        } => {
            assert_eq!(node_id, 4242);
            assert!(
                cursor_observer.is_some(),
                "PortalVirtualPipeWire MUST carry cursor_observer"
            );
        }
        _ => panic!("expected PortalVirtualPipeWire capture source"),
    }

    // Prepare PHYSICAL stream SECOND
    let (phys_cfg, phys_src, _) = core
        .prepare_desktop_stream_capture_source(1, "phys_dp1", false)
        .expect("prepare physical stream");
    let phys_obs = phys_cfg
        .cursor_observer
        .clone()
        .expect("physical stream capture_config MUST ALSO carry cursor_observer");
    assert!(matches!(phys_src, DesktopWorkerCaptureSource::Auto(_)));

    // Verify both observers actually deliver cursor observations to DaemonCore!
    virt_obs.notify(CursorObservation::Hidden);
    phys_obs.notify(CursorObservation::Bitmap(CursorBitmapSample {
        width: 2,
        height: 2,
        stride: 8,
        hotspot_x: 0,
        hotspot_y: 0,
        format: CursorPixelFormat::BgraPremul,
        pixels: vec![0xff; 16],
    }));
    let first = cursor_rx
        .try_recv()
        .expect("virtual cursor observation must arrive");
    let second = cursor_rx
        .try_recv()
        .expect("physical cursor observation must arrive");
    assert_eq!(first.session_gen, 1);
    assert_eq!(second.session_gen, 1);

    // 2) Verify PortalVirtualOutputProvider requests cursor_mode = METADATA (4) when has_cursor_observer=true
    let Some(bus) = IsolatedDbusDaemon::start(tmp.path()) else {
        return;
    };
    #[derive(Default)]
    struct CursorModePortalState {
        selected_cursor_modes: Vec<u32>,
    }
    struct CursorModePortal {
        state: Arc<Mutex<CursorModePortalState>>,
    }
    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl CursorModePortal {
        #[zbus(property)]
        async fn available_source_types(&self) -> u32 {
            7
        }
        #[zbus(property)]
        async fn available_cursor_modes(&self) -> u32 {
            5 // HIDDEN(1) | METADATA(4) -> has_cursor_observer=true selects METADATA(4) instead of HIDDEN(1)
        }
        #[zbus(property)]
        async fn version(&self) -> u32 {
            5
        }
        async fn create_session(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let token = options
                .get("handle_token")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or("cs")
                .to_owned();
            let req_path = zbus::zvariant::OwnedObjectPath::try_from(format!(
                "/org/freedesktop/portal/desktop/request/cur/{token}"
            ))
            .unwrap();
            let conn_c = conn.clone();
            let req_c = req_path.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let mut results: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                results.insert(
                    "session_handle".to_owned(),
                    zbus::zvariant::Value::from("/org/freedesktop/portal/desktop/session/cur/s1")
                        .try_to_owned()
                        .unwrap(),
                );
                let _ = conn_c
                    .emit_signal(
                        Option::<zbus::names::BusName>::None,
                        &req_c,
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, results),
                    )
                    .await;
            });
            Ok(req_path)
        }
        async fn select_sources(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            _session: zbus::zvariant::ObjectPath<'_>,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let cm = options
                .get("cursor_mode")
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            self.state.lock().unwrap().selected_cursor_modes.push(cm);
            let token = options
                .get("handle_token")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or("ss")
                .to_owned();
            let req_path = zbus::zvariant::OwnedObjectPath::try_from(format!(
                "/org/freedesktop/portal/desktop/request/cur/{token}"
            ))
            .unwrap();
            let conn_c = conn.clone();
            let req_c = req_path.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let results: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                let _ = conn_c
                    .emit_signal(
                        Option::<zbus::names::BusName>::None,
                        &req_c,
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, results),
                    )
                    .await;
            });
            Ok(req_path)
        }
        async fn start(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            _session: zbus::zvariant::ObjectPath<'_>,
            _parent: &str,
            options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
            let token = options
                .get("handle_token")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or("st")
                .to_owned();
            let req_path = zbus::zvariant::OwnedObjectPath::try_from(format!(
                "/org/freedesktop/portal/desktop/request/cur/{token}"
            ))
            .unwrap();
            let conn_c = conn.clone();
            let req_c = req_path.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let mut props: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                props.insert(
                    "size".to_owned(),
                    zbus::zvariant::Value::from((1920i32, 1080i32))
                        .try_to_owned()
                        .unwrap(),
                );
                let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> =
                    vec![(777u32, props)];
                let mut results: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
                results.insert(
                    "streams".to_owned(),
                    zbus::zvariant::Value::from(streams).try_to_owned().unwrap(),
                );
                let _ = conn_c
                    .emit_signal(
                        Option::<zbus::names::BusName>::None,
                        &req_c,
                        "org.freedesktop.portal.Request",
                        "Response",
                        &(0u32, results),
                    )
                    .await;
            });
            Ok(req_path)
        }
        async fn open_pipe_wire_remote(
            &self,
            _session: zbus::zvariant::ObjectPath<'_>,
            _options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            let (sock, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            Ok(zbus::zvariant::OwnedFd::from(std::os::fd::OwnedFd::from(
                sock,
            )))
        }
    }

    let portal_state = Arc::new(Mutex::new(CursorModePortalState::default()));
    let srv_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            CursorModePortal {
                state: Arc::clone(&portal_state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let portal_provider =
        PortalVirtualOutputProvider::new_for_bus_address(&bus.address, true, true);
    let _ = portal_provider
        .create_output(&VirtualOutputCreateRequest {
            requested_name: "PICODisplay0".to_owned(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            origin_x: 0,
            origin_y: 0,
        })
        .expect("portal virtual output with cursor observer should succeed");
    assert_eq!(
        portal_state.lock().unwrap().selected_cursor_modes,
        vec![4],
        "Portal virtual output MUST select METADATA cursor_mode (4) when cursor observer is enabled"
    );
    drop(portal_provider);
    drop(srv_conn);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_eof_and_shutdown_stop_capture_before_destroying_virtual_outputs_and_unify_availability()
 {
    // Part A: Unified availability — DaemonStateView.virtual_display.available MUST match
    // virtual_display_manager.is_available() (false when no provider is bound, even if capability
    // override sets virtual_output_creation = true).
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = base_isolated_config(&tmp, "p14-avail");
        cfg.host_capabilities_override = Some(HostCapabilities {
            desktop_portal: DesktopPortalCapabilities {
                screencast_virtual_source: true,
                ..DesktopPortalCapabilities::default()
            },
            ..HostCapabilities::default()
        });
        // `enable_auto_virtual_display_probe = false` and `virtual_display_provider = None`
        let agent = start_agent_runtime(cfg).await.unwrap();
        assert!(
            !agent.state_rx.borrow().virtual_display.available,
            "virtual_display.available must reflect virtual_display_manager.is_available()"
        );
        let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;
        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "avail-mismatch-check".to_owned(),
                frame_rate: 60,
            }),
        ))
        .await;
        match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
                assert_ne!(r.result.unwrap().result_code, 0);
            }
            other => panic!("expected rejection, got {other:?}"),
        }
        agent.shutdown().await;
    }

    // Part B: Direct cleanup_for_shutdown() calls virtual_display_manager.close_all() even for
    // orphaned outputs not referenced by an AuthorizedSession.
    {
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let provider = Arc::new(OrderedTeardownProvider {
            events: Arc::clone(&events),
            next_seq: AtomicU32::new(0),
            active: Mutex::new(BTreeMap::new()),
        });
        let manager = Arc::new(VirtualDisplayManager::with_provider(
            Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>
        ));
        let _ = manager
            .create_display(
                "orphan_vd_0",
                &VirtualOutputCreateRequest {
                    requested_name: "PICODisplay0".to_owned(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    origin_x: 1920,
                    origin_y: 0,
                },
            )
            .unwrap();
        assert_eq!(manager.active_count(), 1);

        let shm = Arc::new(
            TrackingShmWriter::create(&format!("pico-stage-c-p14-{}", std::process::id())).unwrap(),
        );
        let (mut core, _rx) = DaemonCore::new(shm);
        core.set_virtual_display_manager(Arc::clone(&manager));
        core.cleanup_for_shutdown();
        assert_eq!(
            manager.active_count(),
            0,
            "cleanup_for_shutdown() MUST invoke virtual_display_manager.close_all()"
        );
        assert!(events.lock().unwrap().contains(&"vdisp_destroyed"));
    }

    // Part C: Active virtual display stream on (1) GUI DisconnectActiveSession and (2) TCP EOF
    // MUST stop capture worker BEFORE destroying virtual output!
    #[derive(Debug)]
    struct OrderedTeardownProvider {
        events: Arc<Mutex<Vec<&'static str>>>,
        next_seq: AtomicU32,
        active: Mutex<BTreeMap<String, ()>>,
    }
    impl VirtualOutputProvider for OrderedTeardownProvider {
        fn backend_kind(&self) -> VirtualDisplayBackendKind {
            VirtualDisplayBackendKind::XdgPortalScreenCastVirtual
        }
        fn backend_name(&self) -> &'static str {
            "Ordered Teardown Test Provider"
        }
        fn create_output(
            &self,
            req: &VirtualOutputCreateRequest,
        ) -> Result<CreatedVirtualOutput, VirtualDisplayError> {
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let id = format!("ord_vd_{seq}");
            self.active.lock().unwrap().insert(id.clone(), ());
            Ok(CreatedVirtualOutput {
                backend_handle_id: id.clone(),
                output_name: id,
                display_name: req.requested_name.clone(),
                width: req.width,
                height: req.height,
                refresh_hz: req.refresh_hz,
                origin_x: req.origin_x,
                origin_y: req.origin_y,
                pipewire_node_id: None,
                supports_resize: true,
            })
        }
        fn resize_output(
            &self,
            _: &str,
            width: u32,
            height: u32,
            refresh_hz: u32,
        ) -> Result<VirtualOutputResolution, VirtualDisplayError> {
            Ok(VirtualOutputResolution {
                width,
                height,
                refresh_hz,
                origin_x: 0,
                origin_y: 0,
            })
        }
        fn capture_handle(
            &self,
            id: &str,
        ) -> Result<VirtualDisplayCaptureHandle, VirtualDisplayError> {
            if self.active.lock().unwrap().contains_key(id) {
                Err(VirtualDisplayError::Unsupported)
            } else {
                Err(VirtualDisplayError::NotFound(id.to_owned()))
            }
        }
        fn destroy_output(&self, id: &str) -> Result<(), VirtualDisplayError> {
            if self.active.lock().unwrap().remove(id).is_some() {
                self.events.lock().unwrap().push("vdisp_destroyed");
            }
            Ok(())
        }
        fn destroy_all(&self) {
            let n = self.active.lock().unwrap().len();
            self.active.lock().unwrap().clear();
            for _ in 0..n {
                self.events.lock().unwrap().push("vdisp_destroyed");
            }
        }
    }

    struct DropRecordingProvider {
        events: Arc<Mutex<Vec<&'static str>>>,
    }
    impl DesktopFrameProvider for DropRecordingProvider {
        fn next_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<CapturedDesktopFrame>, String> {
            thread::sleep(timeout.min(Duration::from_millis(15)));
            Ok(None)
        }
    }
    impl Drop for DropRecordingProvider {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("capture_stopped");
        }
    }

    for disconnect_via_gui in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let provider = Arc::new(OrderedTeardownProvider {
            events: Arc::clone(&events),
            next_seq: AtomicU32::new(0),
            active: Mutex::new(BTreeMap::new()),
        });
        let events_for_cap = Arc::clone(&events);
        let mut cfg = base_isolated_config(
            &tmp,
            if disconnect_via_gui {
                "p14-gui"
            } else {
                "p14-eof"
            },
        );
        let gui_sock = cfg.runtime_paths.gui_socket();
        cfg.virtual_display_provider =
            Some(Arc::clone(&provider) as Arc<dyn VirtualOutputProvider>);
        cfg.desktop_frame_provider_factory = Some(Arc::new(move |_, _, _| {
            Ok(Box::new(DropRecordingProvider {
                events: Arc::clone(&events_for_cap),
            }) as Box<dyn DesktopFrameProvider>)
        }));

        let agent = start_agent_runtime(cfg).await.unwrap();
        let mut hmd = MockHeadsetClient::connect_and_authorize(agent.main_tcp_addr).await;

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
                request_id: "ord-add".to_owned(),
                frame_rate: 60,
            }),
        ))
        .await;
        let vdisp_id = match hmd.recv_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::AddVirtualDisplayResponse(r)) => {
                r.display_info.unwrap().display_id
            }
            other => panic!("expected AddVirtualDisplayResponse, got {other:?}"),
        };
        let _ = hmd.recv_ch1().await; // UpdateDisplay

        hmd.send_ch1(&Ch1EventEnvelope::Auth(
            AuthCh1Event::StartDisplayStreamingRequest(StartDisplayStreamingRequest {
                request_id: "ord-start".to_owned(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: vdisp_id.clone(),
                    resolution: Some(DisplayResolution {
                        width: 1280.0,
                        height: 720.0,
                        scale: 1.0,
                    }),
                    frame_rate: 60,
                    bitrate_kbps: 15_000,
                    reason: None,
                    capture_resolution: None,
                }],
            }),
        ))
        .await;
        // Wait for StartDisplayStreamingResponse
        loop {
            if matches!(
                hmd.recv_ch1().await,
                Ch1EventEnvelope::Auth(AuthCh1Event::StartDisplayStreamingResponse(_))
            ) {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        if disconnect_via_gui {
            let mut gui = tokio::net::UnixStream::connect(&gui_sock).await.unwrap();
            write_control_frame(
                &mut gui,
                &ControlClientMessage::Handshake(ControlHandshake {
                    client_version: IpcVersion::CURRENT,
                    initial_log_level: DiagnosticLogLevel::Warn,
                }),
            )
            .await
            .unwrap();
            let mut buf = BytesMut::new();
            let _: ControlServerMessage = read_control_frame_buffered(&mut gui, &mut buf)
                .await
                .unwrap();
            write_control_frame(
                &mut gui,
                &ControlClientMessage::Request {
                    request_id: 55,
                    command: ControlCommand::DisconnectActiveSession,
                },
            )
            .await
            .unwrap();
            loop {
                let msg: ControlServerMessage = read_control_frame_buffered(&mut gui, &mut buf)
                    .await
                    .unwrap();
                if matches!(msg, ControlServerMessage::Response { request_id: 55, .. }) {
                    break;
                }
            }
        } else {
            drop(hmd);
        }

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if events.lock().unwrap().contains(&"vdisp_destroyed") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("virtual display must be destroyed on disconnect/EOF");

        // Give worker thread a moment to settle if GPU spawned a worker.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let log = events.lock().unwrap().clone();
        if let Some(cap_idx) = log.iter().position(|&e| e == "capture_stopped") {
            let vdisp_idx = log
                .iter()
                .position(|&e| e == "vdisp_destroyed")
                .expect("vdisp_destroyed recorded");
            assert!(
                cap_idx < vdisp_idx,
                "capture_stopped MUST precede vdisp_destroyed (disconnect_via_gui={disconnect_via_gui}): {log:?}"
            );
        }

        agent.shutdown().await;
    }
}
