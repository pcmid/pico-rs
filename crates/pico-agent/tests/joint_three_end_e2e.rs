use std::ffi::{CStr, c_char};
use std::fs;
use std::mem::{size_of, transmute};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::io::AsFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::BytesMut;
use ksni::{MenuItem, Tray};
use openxr_sys::{
    Action, ActionCreateInfo, ActionSet, ActionSetCreateInfo, ActionSpaceCreateInfo,
    ActionStateBoolean, ActionStateFloat, ActionStateGetInfo, ActionStatePose, ActionStateVector2f,
    ActionSuggestedBinding, ActionType, ActionsSyncInfo, ActiveActionSet, ApplicationInfo, Bool32,
    CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION, CompositionLayerBaseHeader,
    CompositionLayerProjection, CompositionLayerProjectionView, EnvironmentBlendMode, Extent2Di,
    EyeGazeSampleTimeEXT, FormFactor, FrameEndInfo, FrameState, HandEXT, HandJointLocationEXT,
    HandJointLocationsEXT, HandJointsLocateInfoEXT, HandTrackerCreateInfoEXT, HandTrackerEXT,
    Handle, Instance, InstanceCreateFlags, InstanceCreateInfo, InteractionProfileSuggestedBinding,
    NegotiateLoaderInfo, NegotiateRuntimeRequest, Offset2Di, Path as XrPath, Posef as XrPosef,
    Quaternionf as XrQuaternionf, Rect2Di, ReferenceSpaceCreateInfo, ReferenceSpaceType,
    Result as XrResult, Session, SessionActionSetsAttachInfo, SessionBeginInfo, SessionCreateFlags,
    SessionCreateInfo, Space, SpaceLocation, SpaceLocationFlags, SpaceVelocity, Swapchain,
    SwapchainCreateFlags, SwapchainCreateInfo, SwapchainImageBaseHeader, SwapchainImageVulkanKHR,
    SwapchainImageWaitInfo, SwapchainSubImage, SwapchainUsageFlags, SystemGetInfo, SystemId, Time,
    Vector3f as XrVector3f, Version, View, ViewConfigurationType, ViewLocateInfo, ViewState,
    ViewStateFlags, pfn,
};
use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioBridge, AudioError, AudioGateDecision, AudioIoBackend,
    build_pipewire_48khz_s16le_pod,
};
use pico_agent::capabilities::probe_host_capabilities;
use pico_agent::channel_table::{ChannelTable, MediaChannelRole};
use pico_agent::clipboard::{
    ClipboardBackend, ClipboardError, ClipboardSyncController, LocalClipboardOutcome,
    RemoteClipboardOutcome,
};
use pico_agent::connection_slot::VirtualDisplayCleanup;
use pico_agent::daemon_core::{GuiLaunchSpec, make_diag_log};
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::openxr_runtime::{OpenXrRuntimeSwitcher, OpenXrSwitchError, OpenXrSwitchValidator};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::tray::{PicoAgentKsniTray, TrayBackend, TrayMenuSnapshot};
use pico_ipc::control::{
    AudioOutputMode, ChromaHistoryColor, ColorMode, ConnectionStateView, ControlClientMessage,
    ControlCommand, ControlHandshake, ControlServerMessage, DiagnosticFrame, DiagnosticLogLevel,
    FaceTrackingPreset, OpenXrRuntimeChoice, StreamingSettings, VerificationMode,
    VirtualDisplayDesc, VstChromaKey,
};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use pico_ipc::shm::{
    ControllerInputState, EyeGazeState, HAND_JOINT_COUNT, HandJointSample, HandSkeletonState,
    MotionPoseState, PoseFrameData, Posef, Quatf, TrackingShmReader, Vec2f, Vec3f,
};
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_CLOCK_SYNC, CMD_KEEP_ALIVE, CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC,
    SWITCH_NAME_PICO_CONNECT, build_allocate_switch_channel_request,
    build_allocate_switch_channel_response, build_clock_sync_response,
    build_connect_peer_service_request, build_keep_alive_response, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    AuthCh1Event, Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{ClipboardMimeKind, NormalizedClipboard, RawClipboardCandidate};
use pico_protocol::config::HostConnectPolicy;
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, encode_mux_frame_bytes,
    try_decode_mux_frame,
};
use pico_protocol::messages::{
    AddVirtualDisplayRequest, ApplyConnectPermissionRequest, ChangeConfigEvent, ClockSyncRequest,
    ConnectPeerServiceRequest, ConnectToExternalDeviceRequest, ConnectionType, DeviceInfo,
    KeepAliveMessage, PchActiveEvent, PicoConnectState, RESULT_CODE_INIT_CONNECT_PERMISSION,
    ServiceInfo, ServiceType,
};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

/// 串行化联合 E2E 测试，确保进程级环境变量（`PICO_RS_RUNTIME_DIR`）与 `/proc/self/fd` 总计数无并发抖动。
static JOINT_LOCK: std::sync::OnceLock<AsyncMutex<()>> = std::sync::OnceLock::new();

fn joint_lock() -> &'static AsyncMutex<()> {
    JOINT_LOCK.get_or_init(|| AsyncMutex::new(()))
}

// =============================================================================
// 真实编译产物定位器（libopenxr_pico.so & pico-gui 二进制）
// =============================================================================

fn infer_target_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("CARGO_TARGET_DIR")
        && !env_dir.is_empty()
    {
        return Some(PathBuf::from(env_dir));
    }
    for ancestor in exe.ancestors().skip(1) {
        let name = ancestor.file_name().and_then(|n| n.to_str())?;
        if matches!(name, "debug" | "release") {
            return ancestor.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn push_if_matching(
    candidates: &mut Vec<(SystemTime, PathBuf)>,
    path: PathBuf,
    matcher: fn(&Path) -> bool,
) {
    if !matcher(&path) {
        return;
    }
    let canonical = fs::canonicalize(&path).unwrap_or(path);
    if candidates.iter().any(|(_, p)| p == &canonical) {
        return;
    }
    let mtime = fs::metadata(&canonical)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    candidates.push((mtime, canonical));
}

fn is_cdylib(path: &Path) -> bool {
    path.is_file()
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("libopenxr_pico") && n.ends_with(".so"))
}

fn is_gui_bin(path: &Path) -> bool {
    path.is_file()
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "pico-gui")
}

fn collect_artifacts(
    exe: &Path,
    matcher: fn(&Path) -> bool,
    exact: &str,
) -> Vec<(SystemTime, PathBuf)> {
    let mut out = Vec::new();
    let mut roots: Vec<PathBuf> = exe.ancestors().skip(1).map(Path::to_path_buf).collect();
    if let Some(tdir) = infer_target_dir_from_exe(exe) {
        roots.push(tdir.join("debug"));
        roots.push(tdir.join("release"));
    }
    for root in roots {
        push_if_matching(&mut out, root.join(exact), matcher);
        if let Ok(entries) = fs::read_dir(root.join("deps")) {
            for e in entries.flatten() {
                push_if_matching(&mut out, e.path(), matcher);
            }
        }
    }
    out
}

fn locate_or_build_cdylib() -> PathBuf {
    let exe = std::env::current_exe().expect("无法获取当前测试可执行文件路径");
    let mut candidates = collect_artifacts(&exe, is_cdylib, "libopenxr_pico.so");
    if candidates.is_empty() {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "-p", "pico-openxr", "--lib", "--locked"]);
        if std::env::var_os("CARGO_TARGET_DIR").is_none()
            && let Some(tdir) = infer_target_dir_from_exe(&exe)
        {
            cmd.arg("--target-dir").arg(tdir);
        }
        let status = cmd.status().expect("构建 pico-openxr cdylib 失败");
        assert!(status.success(), "构建 pico-openxr cdylib 返回非零状态");
        candidates = collect_artifacts(&exe, is_cdylib, "libopenxr_pico.so");
    }
    candidates
        .into_iter()
        .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
        .map(|(_, p)| p)
        .expect("未找到编译产出的 libopenxr_pico.so")
}

fn locate_or_build_pico_gui_bin() -> PathBuf {
    let exe = std::env::current_exe().expect("无法获取当前测试可执行文件路径");
    let mut candidates = collect_artifacts(&exe, is_gui_bin, "pico-gui");
    if candidates.is_empty() {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "-p", "pico-gui", "--bin", "pico-gui", "--locked"]);
        if std::env::var_os("CARGO_TARGET_DIR").is_none()
            && let Some(tdir) = infer_target_dir_from_exe(&exe)
        {
            cmd.arg("--target-dir").arg(tdir);
        }
        let status = cmd.status().expect("构建 pico-gui 二进制失败");
        assert!(status.success(), "构建 pico-gui 二进制返回非零状态");
        candidates = collect_artifacts(&exe, is_gui_bin, "pico-gui");
    }
    candidates
        .into_iter()
        .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
        .map(|(_, p)| p)
        .expect("未找到编译产出的 pico-gui 二进制")
}

fn count_total_open_fds() -> usize {
    fs::read_dir("/proc/self/fd")
        .expect("无法读取 /proc/self/fd")
        .count()
}

fn count_fds_matching(needle: &str) -> usize {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter(|entry| {
            fs::read_link(entry.path())
                .ok()
                .is_some_and(|target| target.to_string_lossy().contains(needle))
        })
        .count()
}

fn is_pid_zombie(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state == "Z")
}

// =============================================================================
// 无污染内存探针（禁止在测试中向宿主外放音频或污染宿主机剪贴板）
// =============================================================================

#[path = "common/in_memory_vdisp.rs"]
mod in_memory_vdisp;

#[derive(Debug, Default)]
struct ProbeAudioBackend {
    virtual_mic_writes: Arc<Mutex<Vec<Vec<u8>>>>,
    stop_count: Arc<Mutex<u32>>,
}

impl AudioIoBackend for ProbeAudioBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn stop_streams(&mut self) {
        *self.stop_count.lock().unwrap() += 1;
    }
    fn push_virtual_mic_pcm(&mut self, pcm_s16le: &[u8]) -> Result<(), AudioError> {
        self.virtual_mic_writes
            .lock()
            .unwrap()
            .push(pcm_s16le.to_vec());
        Ok(())
    }
}

#[derive(Debug, Default)]
struct ProbeClipboardBackend {
    written: Arc<Mutex<Vec<NormalizedClipboard>>>,
    next_candidates: Arc<Mutex<Vec<RawClipboardCandidate>>>,
}

impl ClipboardBackend for ProbeClipboardBackend {
    fn is_available(&self) -> bool {
        true
    }
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        Ok(self.next_candidates.lock().unwrap().clone())
    }
    fn write_normalized(&self, content: &NormalizedClipboard) -> Result<(), ClipboardError> {
        self.written.lock().unwrap().push(content.clone());
        Ok(())
    }
}

#[derive(Debug, Default)]
struct ProbeVirtualDisplayTracker {
    created: Mutex<Vec<String>>,
    torndown: Mutex<Vec<String>>,
}

impl VirtualDisplayCleanup for ProbeVirtualDisplayTracker {
    fn on_virtual_display_created(&self, desc: &VirtualDisplayDesc) {
        self.created.lock().unwrap().push(desc.display_id.clone());
    }
    fn on_virtual_display_closed(&self, _display_id: &str) {}
    fn on_session_teardown(&self, display_ids: &[String]) {
        self.torndown
            .lock()
            .unwrap()
            .extend(display_ids.iter().cloned());
    }
}

#[derive(Debug, Default)]
struct ProbeTrayBackend {
    snapshots: Arc<Mutex<Vec<TrayMenuSnapshot>>>,
}

impl TrayBackend for ProbeTrayBackend {
    fn is_host_registered(&self) -> bool {
        true
    }
    fn update_menu(&mut self, snapshot: &TrayMenuSnapshot) {
        self.snapshots.lock().unwrap().push(snapshot.clone());
    }
}

#[derive(Debug)]
struct AlwaysFailOpenXrValidator;

impl OpenXrSwitchValidator for AlwaysFailOpenXrValidator {
    fn validate_after_write(
        &self,
        _active_runtime_path: &Path,
        _expected_library_path: &Path,
    ) -> Result<(), OpenXrSwitchError> {
        Err(OpenXrSwitchError::Validation("故障注入校验失败".to_owned()))
    }
}

// =============================================================================
// 模拟头显 TCP 对端
// =============================================================================

struct SimulatedHeadset {
    stream: TcpStream,
    buf: BytesMut,
}

impl SimulatedHeadset {
    async fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.unwrap();
        Self {
            stream,
            buf: BytesMut::with_capacity(64 * 1024),
        }
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    async fn send_ch0(&mut self, pkt: &Ch0Packet) {
        self.send_raw(&pkt.encode_mux_frame().unwrap()).await;
    }

    async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        self.send_raw(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap())
            .await;
    }

    async fn recv_frame(&mut self) -> MuxFrame {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(frame) = try_decode_mux_frame(&mut self.buf).unwrap() {
                    return frame;
                }
                let mut tmp = [0u8; 8192];
                let n = self.stream.read(&mut tmp).await.unwrap();
                assert!(n > 0, "模拟头显读取帧时遇到意外 EOF");
                self.buf.extend_from_slice(&tmp[..n]);
            }
        })
        .await
        .expect("等待头显帧超时")
    }

    async fn recv_next_ch1(&mut self) -> Ch1EventEnvelope {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = self.recv_frame().await;
                if frame.channel == CHANNEL_DEFAULT_PICO_CONNECT {
                    return decode_ch1_event(&frame.payload).unwrap();
                }
            }
        })
        .await
        .expect("等待下一帧 Ch1 事件超时")
    }

    async fn complete_ch0_handshake(&mut self, service_id: &str, pdc_ch: u32) {
        let req = ConnectPeerServiceRequest {
            device_info: Some(DeviceInfo {
                device_id: "joint_hmd_01".to_owned(),
                device_name: "PICO 4 Ultra Joint".to_owned(),
                device_os_type: "Android".to_owned(),
                device_version: "6.3.1".to_owned(),
            }),
            service_info: Some(ServiceInfo {
                service_id: service_id.to_owned(),
                service_name: "PICO".to_owned(),
                service_version: "2.5.6.7".to_owned(),
                service_type: ServiceType::StreamingServiceMrExternal.as_i32(),
            }),
            connection_id: "conn_joint01".to_owned(),
            session_token: String::new(),
        };
        self.send_ch0(&build_connect_peer_service_request(1, &req))
            .await;

        let mut got_resp = false;
        let mut got_alloc = false;
        while !(got_resp && got_alloc) {
            let f = self.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            match Ch0Packet::decode(&f.payload).unwrap() {
                Ch0Packet::Response { seq: 1, .. } => got_resp = true,
                Ch0Packet::Request {
                    cmd: CMD_PROCESS_SERVICE_REQUEST,
                    seq,
                    payload,
                } => {
                    let alloc = decode_allocate_switch_channel(&payload).unwrap();
                    assert_eq!(alloc.service_name, SWITCH_NAME_PICO_CONNECT);
                    assert_eq!(alloc.channel_id, 1);
                    self.send_ch0(&build_allocate_switch_channel_response(seq))
                        .await;
                    got_alloc = true;
                }
                _ => {}
            }
        }

        self.send_ch0(&build_allocate_switch_channel_request(
            2,
            SWITCH_NAME_PICO_CONNECT,
            1,
        ))
        .await;
        self.send_ch0(&build_allocate_switch_channel_request(
            3,
            SWITCH_NAME_PDC,
            pdc_ch,
        ))
        .await;

        match self.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ResetConnectPermission(r)) => {
                assert_eq!(
                    r.reason.unwrap().result_code,
                    RESULT_CODE_INIT_CONNECT_PERMISSION
                );
                assert_eq!(r.state_type, PicoConnectState::Idle.as_i32());
            }
            other => panic!("期望 ResetConnectPermissionEvent，实际收到: {other:?}"),
        }
    }

    async fn apply_permission_and_connect(&mut self) {
        self.send_ch1(&Ch1EventEnvelope::PreAuth(
            PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                device_info: Some(DeviceInfo {
                    device_id: "joint_hmd_01".to_owned(),
                    device_name: "PICO 4 Ultra Joint".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "6.3.1".to_owned(),
                }),
                connection_type: ConnectionType::Tcp.as_i32(),
                token: String::new(),
            }),
        ))
        .await;
        match self.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                assert_eq!(resp.result.unwrap().result_code, 0);
            }
            other => panic!("期望 ApplyConnectPermissionResponse，实际收到: {other:?}"),
        }

        self.send_ch1(&Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectRequest(
            Box::new(ConnectToExternalDeviceRequest {
                external_device_info: None,
                connection_type: ConnectionType::Tcp.as_i32(),
                local_address: "127.0.0.1".to_owned(),
                peer_address: "127.0.0.1".to_owned(),
                is_only_km_reverse_control: false,
                hmd_device_info: Some(DeviceInfo {
                    device_id: "joint_hmd_01".to_owned(),
                    device_name: "PICO 4 Ultra Joint".to_owned(),
                    device_os_type: "Android".to_owned(),
                    device_version: "6.3.1".to_owned(),
                }),
                app_info: None,
            }),
        )))
        .await;
    }
}

async fn connect_control_client(
    sock_path: &Path,
    initial_log_level: DiagnosticLogLevel,
) -> (UnixStream, pico_ipc::control::ControlHandshakeAck) {
    let mut stream = UnixStream::connect(sock_path).await.unwrap();
    write_control_frame(
        &mut stream,
        &ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level,
        }),
    )
    .await
    .unwrap();
    match read_control_frame::<_, ControlServerMessage>(&mut stream)
        .await
        .unwrap()
    {
        ControlServerMessage::HandshakeAck(ack) => (stream, *ack),
        other => panic!("期望 HandshakeAck，实际收到: {other:?}"),
    }
}

async fn wait_control_response<R: tokio::io::AsyncRead + Unpin>(reader: &mut R, expected_id: u64) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_control_frame::<_, ControlServerMessage>(reader)
                .await
                .unwrap()
            {
                ControlServerMessage::Response { request_id, result }
                    if request_id == expected_id =>
                {
                    assert!(
                        result.is_ok(),
                        "控制命令 request_id={expected_id} 返回错误: {result:?}"
                    );
                    return;
                }
                _ => continue,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("等待控制命令 request_id={expected_id} 响应超时"));
}

// =============================================================================
// 联合场景 1：真实 pico-agent ↔ 真实 pico-gui 二进制 + 模拟头显全流程闭环
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joint_real_agent_real_gui_binary_headset_gate_confirm_reject_preempt_19cfg_and_flood() {
    let _serial = joint_lock().lock().await;

    let gui_bin = locate_or_build_pico_gui_bin();
    let cdylib_path = locate_or_build_cdylib();

    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("pico-rs"));
    let active_rt_path = tmp.path().join("openxr/1/active_runtime.json");
    let pico_manifest_path = tmp.path().join("pico-rs/openxr_pico_manifest.json");
    fs::create_dir_all(active_rt_path.parent().unwrap()).unwrap();
    let original_active_json =
        br#"{"file_format_version":"1.0.0","runtime":{"library_path":"/opt/original_oxr.so"}}"#;
    fs::write(&active_rt_path, original_active_json).unwrap();

    let virtual_mic_writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let vdisp_tracker = Arc::new(ProbeVirtualDisplayTracker::default());
    let tray_snapshots = Arc::new(Mutex::new(Vec::<TrayMenuSnapshot>::new()));

    let cfg_file_path = tmp.path().join("agent_config.json");
    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(cfg_file_path.clone());
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.advertise_ipv4_override = Some(Ipv4Addr::new(192, 168, 50, 16));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.ch0_keepalive_interval = Duration::from_millis(80);
    cfg.wireless_confirm_timeout = Duration::from_secs(30);
    cfg.shm_name = format!("pico-joint-s1-{}", std::process::id());
    cfg.initial_connect_policy = Some(HostConnectPolicy {
        verification_mode: VerificationMode::Guest,
        account_user_id: None,
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    });

    // 验证 GuiLaunchSpec::for_runtime_paths 默认透传 PICO_RS_RUNTIME_DIR，并将其程序路径指向真实编译出的 pico-gui 二进制
    assert!(
        cfg.gui_launch_spec
            .env
            .iter()
            .any(|(k, v)| { k == ENV_RUNTIME_DIR && Path::new(v) == runtime_paths.base_dir() })
    );
    let mut launch_spec = GuiLaunchSpec::for_runtime_paths(&runtime_paths);
    launch_spec.program = gui_bin.clone();
    launch_spec
        .env
        .push(("PICO_GUI_SMOKE_EXIT_MS".to_owned(), "1200".to_owned()));
    cfg.gui_launch_spec = launch_spec;

    cfg.openxr_switcher = Some(OpenXrRuntimeSwitcher::new(
        active_rt_path.clone(),
        pico_manifest_path.clone(),
        cdylib_path.clone(),
    ));
    cfg.audio_backend = Some(Box::new(ProbeAudioBackend {
        virtual_mic_writes: Arc::clone(&virtual_mic_writes),
        stop_count: Arc::new(Mutex::new(0)),
    }));
    cfg.tray_backend = Some(Box::new(ProbeTrayBackend {
        snapshots: Arc::clone(&tray_snapshots),
    }));
    cfg.virtual_display_cleanup = Some(vdisp_tracker.clone());
    cfg.virtual_display_provider = Some(Arc::new(
        in_memory_vdisp::InMemoryVirtualOutputProvider::new(),
    ));

    let agent = start_agent_runtime(cfg).await.unwrap();

    // -------------------------------------------------------------------------
    // 1) 三级门禁：Ch0 完成前丢弃非 Ch0/PRC1 帧；PDC 保留不与音频/追踪冲突；未授权拦截 Ch1 与双向音频
    // -------------------------------------------------------------------------
    let mut ch_tbl = ChannelTable::new_tcp_initial();
    assert!(ChannelTable::is_reserved_service_name(SWITCH_NAME_PDC));
    ch_tbl
        .register_named_switch_channel(SWITCH_NAME_PICO_CONNECT, 1)
        .unwrap();
    ch_tbl
        .register_named_switch_channel(SWITCH_NAME_PDC, 7)
        .unwrap();
    let mic_ch = ch_tbl
        .allocate_authorized_media_channel(MediaChannelRole::HeadsetMicInbound)
        .unwrap();
    let trk_ch = ch_tbl
        .allocate_authorized_media_channel(MediaChannelRole::TrackingStream)
        .unwrap();
    assert_ne!(mic_ch, 7);
    assert_ne!(trk_ch, 7);
    assert_ne!(mic_ch, 2);
    assert_ne!(trk_ch, 2);
    assert_ne!(mic_ch, trk_ch);

    // L1：Ch0 握手完成前发送非 Ch0/PRC1 帧必须在独立握手预检阶段直接拒绝并关闭连接，绝不污染主状态机
    {
        let mut illegal_probe = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let pre_ch1 = encode_mux_frame_bytes(1, b"illegal-before-ch0").unwrap();
        let pre_ch9 = encode_mux_frame_bytes(9, b"illegal-ch9").unwrap();
        illegal_probe.write_all(&pre_ch1).await.unwrap();
        let _ = illegal_probe.write_all(&pre_ch9).await;
        let mut eof_buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(2), illegal_probe.read(&mut eof_buf))
            .await
            .expect("非法预检连接必须被及时关闭")
            .unwrap_or(0);
        assert_eq!(n, 0, "Ch0 完成前发非 Ch0/PRC1 帧必须直接断开拒绝");
    }

    let mut hmd1 = SimulatedHeadset::connect(agent.main_tcp_addr).await;
    hmd1.complete_ch0_handshake("joint_hmd_svc_1", 2).await;

    // 未授权态（Ch1Idle）发送 Ch1 业务事件与下行/上行音频必须 100% 拦截
    hmd1.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::PchActive(
        PchActiveEvent {
            active: true,
            show_cursor: true,
        },
    )))
    .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (tx, rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QuerySecurityStats(tx))
                .await
                .unwrap();
            if rx.await.unwrap().blocked_unauth_ch1_events >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("未授权 Ch1 业务事件必须被拦截");

    let dummy_pcm = vec![0x33u8; AUDIO_PCM_10MS_BYTES];
    let (dl_tx, dl_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: dummy_pcm.clone(),
            reply: dl_tx,
        })
        .await
        .unwrap();
    assert_eq!(dl_rx.await.unwrap(), 0);
    hmd1.send_raw(&encode_mux_frame_bytes(3, &dummy_pcm).unwrap())
        .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(virtual_mic_writes.lock().unwrap().is_empty());

    // -------------------------------------------------------------------------
    // 2) 后台无在线 GUI 时自动拉起真实 pico-gui 二进制 + gui.lock 防双开 + 倒计时首包 + 异步回收零僵尸
    // -------------------------------------------------------------------------
    hmd1.apply_permission_and_connect().await;

    // 等待进入 AwaitingWirelessConfirm 且真实 pico-gui 子进程已由 GuiSupervisor 拉起并连入 gui.sock
    let gui_child_pid = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let is_waiting = matches!(
                agent.state_rx.borrow().connection_state,
                ConnectionStateView::AwaitingWirelessConfirm(_)
            );
            let (st_tx, st_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryGuiSupervisorStats(st_tx))
                .await
                .unwrap();
            let (launches, _reaped, running) = st_rx.await.unwrap();

            let (cnt_tx, cnt_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryActiveGuiClients(cnt_tx))
                .await
                .unwrap();
            let active_clients = cnt_rx.await.unwrap();

            let (pid_tx, pid_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryGuiChildPid(pid_tx))
                .await
                .unwrap();
            let child_pid = pid_rx.await.unwrap();

            if is_waiting
                && launches == 1
                && running
                && active_clients >= 1
                && let Some(pid) = child_pid
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("真实 pico-gui 二进制必须由 GuiSupervisor 自动拉起并连入 gui.sock 完成握手");

    // 验证当首个真实 pico-gui 持有 gui.lock 时，第二个真实 pico-gui 实例立即以退出码 2 拒绝双开
    let second_gui_status = Command::new(&gui_bin)
        .env(ENV_RUNTIME_DIR, runtime_paths.base_dir())
        .status()
        .expect("启动第二个 pico-gui 测试单实例锁失败");
    assert_eq!(
        second_gui_status.code(),
        Some(2),
        "第二个 pico-gui 实例必须因 gui.lock 返回退出码 2 (EXIT_CODE_ALREADY_RUNNING)"
    );

    // 验证新连入 gui.sock 客户端首包 HandshakeAck 即带 AwaitingWirelessConfirm 剩余倒计时
    let (mut ctrl_stream, ack) =
        connect_control_client(&runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    let confirm_token = match &ack.initial_state.connection_state {
        ConnectionStateView::AwaitingWirelessConfirm(p) => {
            assert!(
                p.remaining_ms > 0 && p.remaining_ms <= 30_000,
                "首包倒计时应处于 (0, 30000]ms，实际={}",
                p.remaining_ms
            );
            p.request_token
        }
        other => panic!("期望首包为 AwaitingWirelessConfirm，实际为 {other:?}"),
    };

    // 待确认期继续拦截下行音频采集与入站音频通道
    let (dl2_tx, dl2_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: dummy_pcm.clone(),
            reply: dl2_tx,
        })
        .await
        .unwrap();
    assert_eq!(dl2_rx.await.unwrap(), 0);
    assert!(virtual_mic_writes.lock().unwrap().is_empty());

    // 等待首个真实 pico-gui 在 PICO_GUI_SMOKE_EXIT_MS 到期后发送 Detach 正常退出，并被 GuiSupervisor 异步回收且零僵尸
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (st_tx, st_rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryGuiSupervisorStats(st_tx))
                .await
                .unwrap();
            let (launches, reaped, running) = st_rx.await.unwrap();
            if launches == 1 && reaped == 1 && !running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("真实 pico-gui 退出后 GuiSupervisor 必须异步回收退出码");
    assert!(
        !is_pid_zombie(gui_child_pid),
        "pico-gui 子进程 pid={gui_child_pid} 不应残留为 <defunct> 僵尸进程"
    );

    // -------------------------------------------------------------------------
    // 3) 30 秒确认期内主动拒绝双帧 -> Ch1Idle；重新发起并同意 -> Authorized + Ch0 保活与四时间戳 NTP
    // -------------------------------------------------------------------------
    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 101,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: confirm_token,
                accept: false,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 101).await;

    // 核验头显准确收到拒绝双帧：① ConnectToExternalDeviceResponse(Failed, Idle) + ② UpdateDeviceStateEvent(Idle)
    match hmd1.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(r)) => {
            assert_ne!(r.result.unwrap().result_code, 0);
            assert_eq!(r.state_type, PicoConnectState::Idle.as_i32());
        }
        other => {
            panic!("拒绝首帧期望 ConnectToExternalDeviceResponse(Failed, Idle)，实际: {other:?}")
        }
    }
    match hmd1.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateDeviceState(ev)) => {
            assert_eq!(ev.state_type, PicoConnectState::Idle.as_i32());
        }
        other => panic!("拒绝第二帧期望 UpdateDeviceStateEvent(Idle)，实际: {other:?}"),
    }
    assert!(matches!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    ));
    assert!(!agent.state_rx.borrow().disconnect_enabled);

    // 再次发起连接并同意 -> Authorized
    hmd1.apply_permission_and_connect().await;
    let accept_token = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ConnectionStateView::AwaitingWirelessConfirm(p) =
                &agent.state_rx.borrow().connection_state
            {
                return p.request_token;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 102,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: accept_token,
                accept: true,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 102).await;

    match hmd1.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ConnectResponse(r)) => {
            assert_eq!(r.result.unwrap().result_code, 0);
            assert_eq!(r.state_type, PicoConnectState::Connected.as_i32());
        }
        other => panic!("同意连接首帧期望 ConnectResponse(Success, Connected)，实际: {other:?}"),
    }
    match hmd1.recv_next_ch1().await {
        Ch1EventEnvelope::PreAuth(PreAuthCh1Event::UpdateGameEnvState(ev)) => {
            let caps = &agent.state_rx.borrow().host_capabilities.video_and_memory;
            let expected_code = if !caps.supported_codecs.is_empty() {
                0
            } else {
                -1
            };
            assert_eq!(ev.result.unwrap().result_code, expected_code);
        }
        other => panic!("同意连接第二帧期望 UpdateGameEnvState，实际: {other:?}"),
    }

    // 响应一轮 Ch0 KeepAlive + 四时间戳 ClockSync NTP，验证写入 PICOTRK2 RTT
    let mut answered_ka = false;
    let mut answered_cs = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !(answered_ka && answered_cs) {
            let f = hmd1.recv_frame().await;
            if f.channel != CHANNEL_CH0 {
                continue;
            }
            if let Ok(Ch0Packet::Request { cmd, seq, payload }) = Ch0Packet::decode(&f.payload) {
                if cmd == CMD_KEEP_ALIVE && !answered_ka {
                    let req = KeepAliveMessage::decode(payload.as_ref()).unwrap();
                    hmd1.send_ch0(&build_keep_alive_response(seq, &req)).await;
                    answered_ka = true;
                } else if cmd == CMD_CLOCK_SYNC && !answered_cs {
                    let req = ClockSyncRequest::decode(payload.as_ref()).unwrap();
                    let t2 = MonotonicNs::now_non_negative_us();
                    let t3 = MonotonicNs::now_non_negative_us();
                    let resp = pico_protocol::messages::ClockSyncResponse {
                        seq: req.seq,
                        client_send_us: req.client_send_us,
                        server_recv_us: t2,
                        server_send_us: t3,
                    };
                    hmd1.send_ch0(&build_clock_sync_response(seq, &resp)).await;
                    answered_cs = true;
                }
            }
        }
    })
    .await
    .expect("Authorized 后必须持续完成 Ch0 KeepAlive 与四时间戳 NTP 时钟同步");

    let gen1 = agent.media_gate.current_authorized_gen();
    assert!(gen1 > 0);
    let (dl_ok_tx, dl_ok_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: dummy_pcm.clone(),
            reply: dl_ok_tx,
        })
        .await
        .unwrap();
    assert_eq!(dl_ok_rx.await.unwrap(), 0);

    // -------------------------------------------------------------------------
    // 4) 新连接抢占 RAII 自动清理（活跃虚拟屏 + PICOTRK2 按世代清零 + 媒体门禁切换 + 定时器取消）
    // -------------------------------------------------------------------------
    hmd1.send_ch1(&Ch1EventEnvelope::Auth(
        AuthCh1Event::AddVirtualDisplayRequest(AddVirtualDisplayRequest {
            request_id: "vdisp-req-1".to_owned(),
            frame_rate: 90,
        }),
    ))
    .await;
    let _ = hmd1.recv_next_ch1().await; // AddVirtualDisplayResponse
    let _ = hmd1.recv_next_ch1().await; // UpdateDisplay(add=true)
    assert_eq!(vdisp_tracker.created.lock().unwrap().len(), 1);

    // 写入有效位姿到 PICOTRK2 并确认只读映射可读到
    let ro_fd = agent.shm_writer.export_readonly_fd().unwrap();
    let shm_reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    agent.shm_writer.publish_pose(
        gen1,
        &PoseFrameData {
            sample_time: MonotonicNs::now(),
            hmd: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: 0.3,
                        y: 1.6,
                        z: -0.2,
                    },
                },
                flags: 0x0F,
                ..MotionPoseState::default()
            },
            ..PoseFrameData::default()
        },
    );
    assert!(shm_reader.read_latest_pose().is_some());

    // L1：活跃 AuthorizedSession 期间，空 TCP 扫描、HTTP 垃圾探测与陌生设备 Ch0+Ch1 查询均绝不能踢掉当前会话！
    {
        let _idle_scanner = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let mut garbage_scanner = TcpStream::connect(agent.main_tcp_addr).await.unwrap();
        let _ = garbage_scanner
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;

        let mut stranger = SimulatedHeadset::connect(agent.main_tcp_addr).await;
        stranger.complete_ch0_handshake("stranger_hmd_999", 2).await;
        stranger
            .send_ch1(&Ch1EventEnvelope::PreAuth(
                PreAuthCh1Event::ApplyConnectPermissionRequest(ApplyConnectPermissionRequest {
                    device_info: Some(DeviceInfo {
                        device_id: "stranger_dev_999".to_owned(),
                        device_name: "Stranger".to_owned(),
                        device_os_type: "Android".to_owned(),
                        device_version: "6.3.1".to_owned(),
                    }),
                    connection_type: ConnectionType::Tcp.as_i32(),
                    token: String::new(),
                }),
            ))
            .await;
        match stranger.recv_next_ch1().await {
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::ApplyConnectPermissionResponse(resp)) => {
                assert_eq!(resp.result.unwrap().result_code, 0);
                assert_eq!(
                    resp.state_type,
                    PicoConnectState::Connected.as_i32(),
                    "陌生设备在活跃会话期间查询必须收到 Connected 状态而非踢掉原会话"
                );
            }
            other => panic!("期望陌生设备收到 ApplyConnectPermissionResponse(Connected)，实际: {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(vdisp_tracker.torndown.lock().unwrap().len(), 0);
        assert!(shm_reader.read_latest_pose().is_some());
        assert_eq!(agent.media_gate.current_authorized_gen(), gen1);
    }

    // 同设备合法重连完成 Ch0 握手 + Ch1 鉴权 -> 验证虚拟屏自动 RAII 清理、PICOTRK2 按世代清零、旧 gen1 音频被立即拦截
    let mut hmd2 = SimulatedHeadset::connect(agent.main_tcp_addr).await;
    hmd2.complete_ch0_handshake("joint_hmd_svc_1", 2).await;
    hmd2.apply_permission_and_connect().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if vdisp_tracker.torndown.lock().unwrap().len() == 1
                && shm_reader.read_latest_pose().is_none()
                && agent.media_gate.current_authorized_gen() == 0
                && matches!(
                    agent.state_rx.borrow().connection_state,
                    ConnectionStateView::AwaitingWirelessConfirm(_)
                )
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("同设备通过 Ch1 鉴权重连必须自动清理虚拟屏、按世代清零 PICOTRK2、撤销旧媒体门禁并进入待确认态");

    let (stale_tx, stale_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::TriggerDownlinkAudioCapture {
            pcm: dummy_pcm.clone(),
            reply: stale_tx,
        })
        .await
        .unwrap();
    assert_eq!(stale_rx.await.unwrap(), 0);

    // 验证 AwaitingWirelessConfirm 下，同设备（joint_hmd_svc_1）通过 Ch1 鉴权重连可以取消挂起的 30 秒确认定时器并刷新确认令牌
    let mut hmd3 = SimulatedHeadset::connect(agent.main_tcp_addr).await;
    hmd3.complete_ch0_handshake("joint_hmd_svc_1", 2).await;
    hmd3.apply_permission_and_connect().await;
    let tok3 = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ConnectionStateView::AwaitingWirelessConfirm(p) =
                &agent.state_rx.borrow().connection_state
            {
                return p.request_token;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 103,
            command: ControlCommand::RespondWirelessConfirm {
                request_token: tok3,
                accept: true,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 103).await;
    let _ = hmd3.recv_next_ch1().await; // ConnectResponse(Success)
    let _ = hmd3.recv_next_ch1().await; // UpdateGameEnvState
    let gen3 = agent.media_gate.current_authorized_gen();
    assert!(gen3 > gen1);

    // -------------------------------------------------------------------------
    // 5) 19 组 ChangeConfigEvent 双向同步、无损三字段与 connect.* 信任边界
    // -------------------------------------------------------------------------
    let updated_settings = StreamingSettings {
        desktop_sharpen_pct: 65,
        desktop_mipmap_bias: -0.75,
        desktop_clipboard: true,
        game_performance_panel: true,
        game_asw: true,
        game_sharpen_pct: 45,
        game_super_resolution: true,
        game_color_mode: ColorMode::Rec2020,
        game_gamma_ui: 1.12,
        developer_mode: false,
        alpha_enabled: true,
        depth_enabled: true,
        vst_chroma_key: Some(VstChromaKey {
            enabled: true,
            algorithm: 3,
            key_color: [0.0, 1.0, 0.0],
            similarity: 0.35,
            smoothness: 0.15,
            spill: 0.2,
            saturation_guard: 0.25,
            sv_weight: 0.5,
            transparency: 0.9,
            history_colors: vec![ChromaHistoryColor {
                key_color: [0.0, 1.0, 0.0],
                transparency: 0.9,
            }],
        }),
        game_hand_tracking: true,
        game_controller_sensitivity_pct: 70,
        game_face_tracking: FaceTrackingPreset::VrcftCompat,
        game_auto_bitrate: false,
        audio_desktop_spatial_enabled: false,
        audio_mic_enabled: false,
        audio_output: AudioOutputMode::Hmd,
        ..StreamingSettings::default()
    };

    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 104,
            command: ControlCommand::UpdateStreamingSettings(updated_settings.clone()),
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 104).await;

    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 1045,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 1045).await;

    // 收集头显收到的增量 ChangeConfigEvent，确认含 alpha/depth 与其他配置，且本地无损保留三字段
    let mut peer_cfg_jsons = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match tokio::time::timeout(Duration::from_millis(250), hmd3.recv_next_ch1()).await {
                Ok(Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ev))) => {
                    peer_cfg_jsons.push(ev.config_json_string);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    })
    .await
    .unwrap();
    assert!(
        peer_cfg_jsons.len() >= 10,
        "19 组全量修改应下发多条 ChangeConfigEvent，实际={}",
        peer_cfg_jsons.len()
    );
    let current_snap = agent.state_rx.borrow().clone();
    assert!(!current_snap.streaming_settings.developer_mode);
    assert!(current_snap.streaming_settings.alpha_enabled);
    assert!(current_snap.streaming_settings.depth_enabled);
    assert_eq!(current_snap.streaming_settings.game_sharpen_pct, 45);
    assert!(current_snap.openxr_runtime.is_pico_active);
    assert_eq!(
        current_snap.openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::OpenXr)
    );

    // 模拟头显发回夹带 connect.* 的 ChangeConfigEvent：串流字段同步，HostConnectPolicy 物理零改动
    let policy_before = current_snap.connect_policy.clone();
    let hostile_peer_cfg = serde_json::json!({
        "game": { "sharpenRate": 0.55 },
        "connect": {
            "verificationMode": "same_account",
            "confirmWirelessConnect": false,
            "autoConnect": true,
            "autoKmReverseControl": true,
            "accountUserId": "malicious_peer_uid"
        }
    })
    .to_string();
    hmd3.send_ch1(&Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(
        ChangeConfigEvent {
            config_json_string: hostile_peer_cfg,
        },
    )))
    .await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let s = agent.state_rx.borrow().clone();
            if s.streaming_settings.game_sharpen_pct == 55 {
                assert_eq!(
                    s.connect_policy, policy_before,
                    "头显 ChangeConfigEvent 中的 connect.* 绝不能修改 HostConnectPolicy"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("头显合法串流参数变更应同步到快照且 HostConnectPolicy 零改动");

    let (sec_tx, sec_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QuerySecurityStats(sec_tx))
        .await
        .unwrap();
    assert!(sec_rx.await.unwrap().ignored_peer_connect_fields >= 4);

    // 验证在线 Authorized 会话中通过 SetSystemOpenXrRuntime 回滚与再激活时，
    // DaemonStateView.openxr_runtime.preferred_runtime 与落盘配置文件严格一致，且不向头显发送 game.runtime ChangeConfigEvent
    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 105,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: false,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 105).await;
    assert!(!agent.state_rx.borrow().openxr_runtime.is_pico_active);
    assert_eq!(
        agent.state_rx.borrow().openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    let persisted_after_rollback: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_file_path).unwrap()).unwrap();
    assert_eq!(
        persisted_after_rollback["openxr_preferred_runtime"].as_str(),
        Some("steamxr")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(120), async {
            loop {
                if let Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ev)) =
                    hmd3.recv_next_ch1().await
                    && ev.config_json_string.contains("\"runtime\"")
                {
                    return ev.config_json_string;
                }
            }
        })
        .await
        .is_err(),
        "SetSystemOpenXrRuntime 回滚不应向在线头显发送 game.runtime ChangeConfigEvent"
    );

    write_control_frame(
        &mut ctrl_stream,
        &ControlClientMessage::Request {
            request_id: 106,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut ctrl_stream, 106).await;
    assert!(agent.state_rx.borrow().openxr_runtime.is_pico_active);
    assert_eq!(
        agent.state_rx.borrow().openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    let persisted_after_activate: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_file_path).unwrap()).unwrap();
    assert_eq!(
        persisted_after_activate["openxr_preferred_runtime"].as_str(),
        Some("openxr")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(120), async {
            loop {
                if let Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(ev)) =
                    hmd3.recv_next_ch1().await
                    && ev.config_json_string.contains("\"runtime\"")
                {
                    return ev.config_json_string;
                }
            }
        })
        .await
        .is_err(),
        "SetSystemOpenXrRuntime 激活不应向在线头显发送 game.runtime ChangeConfigEvent"
    );

    // -------------------------------------------------------------------------
    // 6) 5,000 条 Trace 日志洪峰 + SetLogLevel(Warn -> Trace -> Warn) + 精准增量计数 + Detach 后台存活
    // -------------------------------------------------------------------------
    let (mut cr, mut cw) = ctrl_stream.into_split();

    // 默认 Warn 期间推送 Trace 日志必须被过滤
    agent
        .control_tx
        .send(RuntimeControlCommand::PushDiagnosticLog(make_diag_log(
            DiagnosticLogLevel::Trace,
            "joint",
            "filtered-at-warn",
        )))
        .await
        .unwrap();

    // 切日志页动态提级至 Trace
    write_control_frame(
        &mut cw,
        &ControlClientMessage::Request {
            request_id: 200,
            command: ControlCommand::SetLogLevel {
                min_level: DiagnosticLogLevel::Trace,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut cr, 200).await;

    // 瞬间灌入 5,000 条 Trace 日志并并发发送 8 条控制命令 + 刷新状态快照
    let burst: Vec<_> = (0..5_000)
        .map(|i| {
            make_diag_log(
                DiagnosticLogLevel::Trace,
                "joint-flood",
                format!("trace-{i}"),
            )
        })
        .collect();
    agent
        .control_tx
        .send(RuntimeControlCommand::PushDiagnosticLogBurst(burst))
        .await
        .unwrap();

    for req_id in 201u64..=208u64 {
        write_control_frame(
            &mut cw,
            &ControlClientMessage::Request {
                request_id: req_id,
                command: ControlCommand::UpdateConnectPolicy {
                    confirm_wireless_connect: true,
                    auto_connect: req_id == 208,
                    auto_km_reverse_control: false,
                },
            },
        )
        .await
        .unwrap();
    }
    let (rev_tx, rev_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::PublishSnapshotNow(rev_tx))
        .await
        .unwrap();
    let target_rev = rev_rx.await.unwrap();

    let mut got_resps = Vec::new();
    let mut sum_dropped = 0u64;
    let mut received_trace = 0u64;
    let mut latest_snap = None;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_control_frame::<_, ControlServerMessage>(&mut cr)
                .await
                .unwrap()
            {
                ControlServerMessage::Response { request_id, result } => {
                    assert!(result.is_ok());
                    got_resps.push(request_id);
                }
                ControlServerMessage::StateSnapshot(s) => {
                    latest_snap = Some(*s);
                }
                ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch {
                    dropped_logs,
                    entries,
                }) => {
                    sum_dropped = sum_dropped.saturating_add(dropped_logs);
                    received_trace +=
                        entries.iter().filter(|e| e.target == "joint-flood").count() as u64;
                }
                _ => {}
            }

            let reached_latest = if got_resps.len() == 8 {
                let required_rev = agent.state_rx.borrow().revision.max(target_rev);
                latest_snap
                    .as_ref()
                    .is_some_and(|s| s.revision >= required_rev)
            } else {
                false
            };
            if got_resps.len() == 8
                && sum_dropped > 0
                && reached_latest
                && received_trace + sum_dropped == 5_000
            {
                break;
            }
        }
    })
    .await
    .expect(
        "5,000 条 Trace 洪峰下必须同时满足命令零丢、最新快照送达且 received+sum(dropped)==5000",
    );

    got_resps.sort();
    assert_eq!(got_resps, (201u64..=208u64).collect::<Vec<_>>());
    assert!(sum_dropped >= 4_000);
    assert_eq!(
        received_trace + sum_dropped,
        5_000,
        "服务端 per-batch dropped_logs 增量与送达条数必须精确守恒"
    );
    let final_snap = latest_snap.unwrap();
    assert!(final_snap.revision >= target_rev);
    assert!(final_snap.connect_policy.auto_connect);

    // 离开日志页恢复 Warn 订阅：后续 Trace 日志立即不再送达，仅 Error 哨兵送达
    write_control_frame(
        &mut cw,
        &ControlClientMessage::Request {
            request_id: 209,
            command: ControlCommand::SetLogLevel {
                min_level: DiagnosticLogLevel::Warn,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut cr, 209).await;
    for i in 0..32 {
        agent
            .control_tx
            .send(RuntimeControlCommand::PushDiagnosticLog(make_diag_log(
                DiagnosticLogLevel::Trace,
                "after-downgrade-trace",
                format!("drop-me-{i}"),
            )))
            .await
            .unwrap();
    }
    agent
        .control_tx
        .send(RuntimeControlCommand::PushDiagnosticLog(make_diag_log(
            DiagnosticLogLevel::Error,
            "after-downgrade-sentinel",
            "must-arrive",
        )))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch { entries, .. }) =
                read_control_frame::<_, ControlServerMessage>(&mut cr)
                    .await
                    .unwrap()
            {
                for e in &entries {
                    assert_ne!(
                        e.target, "after-downgrade-trace",
                        "切回 Warn 后绝不能再收到 Trace 日志"
                    );
                }
                if entries
                    .iter()
                    .any(|e| e.target == "after-downgrade-sentinel")
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("切回 Warn 后 Error 哨兵必须送达且零 Trace 泄露");

    // -------------------------------------------------------------------------
    // 7) 应用层断开保持底层 TCP 保活 + ksni 托盘断开按钮置灰 + OpenXR 切换/回滚 + Detach 后台存活
    // -------------------------------------------------------------------------
    write_control_frame(
        &mut cw,
        &ControlClientMessage::Request {
            request_id: 210,
            command: ControlCommand::DisconnectActiveSession,
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut cr, 210).await;
    loop {
        match hmd3.recv_next_ch1().await {
            Ch1EventEnvelope::Auth(AuthCh1Event::ChangeConfig(_)) => continue,
            Ch1EventEnvelope::PreAuth(PreAuthCh1Event::DisconnectRequest(_)) => break,
            other => panic!("主动断开期望发送 DisconnectFromPeerDeviceRequest，实际: {other:?}"),
        }
    }
    assert!(matches!(
        agent.state_rx.borrow().connection_state,
        ConnectionStateView::Ch1Idle
    ));
    assert!(!agent.state_rx.borrow().disconnect_enabled);

    // 验证底层 TCP 在应用层断开后保持空闲保活（仍能继续收到 Ch0 KeepAlive）
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let f = hmd3.recv_frame().await;
            if f.channel == CHANNEL_CH0
                && let Ok(Ch0Packet::Request {
                    cmd: CMD_KEEP_ALIVE,
                    ..
                }) = Ch0Packet::decode(&f.payload)
            {
                break;
            }
        }
    })
    .await
    .expect("应用层断开后底层 TCP 必须继续 Ch0 保活");

    // 验证 ksni 托盘菜单断开项在 Ch1Idle 下严格置灰
    let (tray_tx, tray_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryTraySnapshot(tray_tx))
        .await
        .unwrap();
    let tray_snap = tray_rx.await.unwrap();
    assert!(!tray_snap.disconnect_enabled);
    assert!(!tray_snap.disconnect_item().unwrap().enabled);
    let ksni_tray = PicoAgentKsniTray::new(tray_snap, None);
    let ksni_disconnect_enabled = ksni_tray.menu().into_iter().find_map(|item| match item {
        MenuItem::Standard(s) if s.label == "断开连接" => Some(s.enabled),
        _ => None,
    });
    assert_eq!(ksni_disconnect_enabled, Some(false));

    // 验证 active_runtime.json 指向真实 libopenxr_pico.so，并验证回滚与写后校验失败自动回滚
    let active_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&active_rt_path).unwrap()).unwrap();
    assert_eq!(
        active_json["runtime"]["library_path"].as_str(),
        Some(cdylib_path.to_string_lossy().as_ref())
    );
    write_control_frame(
        &mut cw,
        &ControlClientMessage::Request {
            request_id: 211,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: false,
            },
        },
    )
    .await
    .unwrap();
    wait_control_response(&mut cr, 211).await;
    assert_eq!(fs::read(&active_rt_path).unwrap(), original_active_json);
    assert!(!agent.state_rx.borrow().openxr_runtime.is_pico_active);
    assert_eq!(
        agent.state_rx.borrow().openxr_runtime.preferred_runtime,
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    let persisted_final: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_file_path).unwrap()).unwrap();
    assert_eq!(
        persisted_final["openxr_preferred_runtime"].as_str(),
        Some("steamxr")
    );

    // 写后校验失败时必须自动回滚原文件字节
    let mut failing_switcher = OpenXrRuntimeSwitcher::new(
        active_rt_path.clone(),
        pico_manifest_path.clone(),
        cdylib_path.clone(),
    )
    .with_validator(Box::new(AlwaysFailOpenXrValidator));
    assert!(
        failing_switcher
            .switch_to(OpenXrRuntimeChoice::OpenXr)
            .is_err()
    );
    assert_eq!(fs::read(&active_rt_path).unwrap(), original_active_json);

    // GUI 发 Detach 退出后，pico-agent 继续存活并接受新客户端连接
    write_control_frame(&mut cw, &ControlClientMessage::Detach)
        .await
        .unwrap();
    drop(cw);
    drop(cr);

    let (mut ctrl2, ack2) =
        connect_control_client(&runtime_paths.gui_socket(), DiagnosticLogLevel::Warn).await;
    assert_eq!(ack2.initial_state.streaming_settings.game_sharpen_pct, 55);
    write_control_frame(&mut ctrl2, &ControlClientMessage::Detach)
        .await
        .unwrap();
    drop(ctrl2);

    drop(hmd1);
    drop(hmd2);
    drop(hmd3);
    agent.shutdown().await;
}

// =============================================================================
// 联合场景 2：libloading 动态加载真实 libopenxr_pico.so ↔ 真实 pico-agent openxr.sock + PICOTRK2
// =============================================================================

fn fixed_cstr<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (dst, &b) in buf.iter_mut().take(N - 1).zip(s.as_bytes()) {
        *dst = b as c_char;
    }
    buf
}

fn identity_xr_pose() -> XrPosef {
    XrPosef {
        orientation: XrQuaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: XrVector3f {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joint_real_openxr_cdylib_and_real_agent_full_frame_loop_profiles_extensions_and_zero_fd_leak()
 {
    let _serial = joint_lock().lock().await;

    let cdylib_path = locate_or_build_cdylib();
    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("pico-rs"));

    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.swapchain_alloc_mode = SwapchainAllocMode::HeadlessGpuFd {
        slot_count: 3,
        has_sync_semaphore: true,
    };
    cfg.frame_consume_mode = FrameConsumeMode::Immediate;
    cfg.shm_name = format!("pico-joint-oxr-{}", std::process::id());

    let agent = start_agent_runtime(cfg).await.unwrap();
    let grant = agent.media_gate.grant();

    // 写入完整真实 PICOTRK2 帧（HMD 含线速度/角速度 + 左右手柄 + 26 关节手势 + 眼动追踪）
    let sample_time = MonotonicNs::now();
    let mut left_joints = [HandJointSample::default(); HAND_JOINT_COUNT];
    let mut right_joints = [HandJointSample::default(); HAND_JOINT_COUNT];
    for i in 0..HAND_JOINT_COUNT {
        left_joints[i] = HandJointSample {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: -0.25 + (i as f32) * 0.005,
                    y: 1.25,
                    z: -0.35,
                },
            },
            radius: 0.012,
            flags: 0x0F,
            velocity_flags: 0,
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
        };
        right_joints[i] = HandJointSample {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 0.25 + (i as f32) * 0.005,
                    y: 1.25,
                    z: -0.35,
                },
            },
            radius: 0.012,
            flags: 0x0F,
            velocity_flags: 0,
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
        };
    }

    let pose_frame = PoseFrameData {
        sample_time,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 1.0,
                    y: 1.7,
                    z: -0.5,
                },
            },
            linear_velocity: Vec3f {
                x: 2.0,
                y: 0.0,
                z: 0.0,
            },
            angular_velocity: Vec3f {
                x: 0.0,
                y: 0.5,
                z: 0.0,
            },
            flags: 0x3F,
        },
        left_controller: ControllerInputState {
            motion: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: -0.3,
                        y: 1.2,
                        z: -0.4,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            buttons_pressed: (1 << 0) | (1 << 5) | (1 << 6), // X + Trigger + Grip
            buttons_touched: (1 << 0) | (1 << 5) | (1 << 6),
            thumbstick: Vec2f { x: 0.6, y: -0.4 },
            trigger_value: 0.85,
            grip_value: 0.9,
            active: 1,
            _pad: [0; 7],
        },
        right_controller: ControllerInputState {
            motion: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: 0.3,
                        y: 1.2,
                        z: -0.4,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            buttons_pressed: (1 << 0) | (1 << 1) | (1 << 5), // A + B + Trigger
            buttons_touched: (1 << 0) | (1 << 1) | (1 << 5),
            thumbstick: Vec2f { x: -0.3, y: 0.7 },
            trigger_value: 0.95,
            grip_value: 0.2,
            active: 1,
            _pad: [0; 7],
        },
        left_hand: HandSkeletonState {
            joints: left_joints,
            active: 1,
            _pad: [0; 7],
        },
        right_hand: HandSkeletonState {
            joints: right_joints,
            active: 1,
            _pad: [0; 7],
        },
        eye_gaze: EyeGazeState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 1.0,
                    y: 1.7,
                    z: -0.6,
                },
            },
            active: 1,
            _pad: [0; 3],
        },
        ..PoseFrameData::default()
    };
    agent
        .shm_writer
        .publish_pose(grant.generation(), &pose_frame);

    let control_tx = agent.control_tx.clone();
    let rt_handle = tokio::runtime::Handle::current();
    let runtime_dir_for_oxr = runtime_paths.base_dir().to_path_buf();
    let state_rx = agent.state_rx.clone();

    tokio::task::spawn_blocking(move || {
        // 仅设置与 pico-agent / pico-gui 统一的 PICO_RS_RUNTIME_DIR，清除 PICO_OPENXR_SOCKET 验证三端路径完全对齐
        let prev_runtime_dir = std::env::var_os(ENV_RUNTIME_DIR);
        let prev_oxr_sock = std::env::var_os("PICO_OPENXR_SOCKET");
        // SAFETY: 持有 `JOINT_LOCK` 互斥，测试进程内独占修改环境变量。
        unsafe {
            std::env::remove_var("PICO_OPENXR_SOCKET");
            std::env::set_var(ENV_RUNTIME_DIR, &runtime_dir_for_oxr);
        }

        // 先加载 cdylib 并记录动态库加载完成后的基准 FD 数量，随后执行 4 轮完整周期校验严格零泄漏
        let lib = unsafe { libloading::Library::new(&cdylib_path) }
            .expect("libloading 加载真实 libopenxr_pico.so 失败");

        let negotiate: libloading::Symbol<'_, pfn::NegotiateLoaderRuntimeInterface> = unsafe {
            lib.get(b"xrNegotiateLoaderRuntimeInterface\0")
                .expect("缺少唯一导出符号 xrNegotiateLoaderRuntimeInterface")
        };

        let loader_info = NegotiateLoaderInfo {
            struct_type: NegotiateLoaderInfo::TYPE,
            struct_version: NegotiateLoaderInfo::VERSION,
            struct_size: size_of::<NegotiateLoaderInfo>(),
            min_interface_version: 1,
            max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
            min_api_version: Version::new(1, 0, 0),
            max_api_version: Version::new(1, 1, 0xFFFF),
        };
        let mut rt_req = NegotiateRuntimeRequest {
            struct_type: NegotiateRuntimeRequest::TYPE,
            struct_version: NegotiateRuntimeRequest::VERSION,
            struct_size: size_of::<NegotiateRuntimeRequest>(),
            runtime_interface_version: 0,
            runtime_api_version: Version::new(0, 0, 0),
            get_instance_proc_addr: None,
        };
        assert_eq!(
            unsafe { negotiate(&raw const loader_info, &raw mut rt_req) },
            XrResult::SUCCESS
        );
        assert_eq!(rt_req.runtime_api_version, CURRENT_API_VERSION);
        let gipa = rt_req.get_instance_proc_addr.unwrap();

        let mut create_inst_raw: Option<pfn::VoidFunction> = None;
        assert_eq!(
            unsafe { gipa(Instance::NULL, c"xrCreateInstance".as_ptr(), &raw mut create_inst_raw) },
            XrResult::SUCCESS
        );
        let xr_create_instance: pfn::CreateInstance = unsafe { transmute(create_inst_raw.unwrap()) };

        let ext_names = [
            c"XR_MND_headless".as_ptr(),
            c"XR_KHR_convert_timespec_time".as_ptr(),
            c"XR_EXT_hand_tracking".as_ptr(),
            c"XR_EXT_eye_gaze_interaction".as_ptr(),
            c"XR_BD_controller_interaction".as_ptr(),
        ];
        let inst_ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: fixed_cstr::<128>("pico-joint-e2e"),
                application_version: 1,
                engine_name: fixed_cstr::<128>("pico-rs"),
                engine_version: 2,
                api_version: Version::new(1, 0, 0),
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: ext_names.len() as u32,
            enabled_extension_names: ext_names.as_ptr(),
        };

        assert_eq!(count_fds_matching("pico-swapchain-"), 0);
        let baseline_total_fds = count_total_open_fds();

        for round in 0..4u32 {
            let mut inst = Instance::NULL;
            assert_eq!(
                unsafe { xr_create_instance(&raw const inst_ci, &raw mut inst) },
                XrResult::SUCCESS
            );

            let load = |name: &CStr| -> pfn::VoidFunction {
                let mut f: Option<pfn::VoidFunction> = None;
                assert_eq!(
                    unsafe { gipa(inst, name.as_ptr(), &raw mut f) },
                    XrResult::SUCCESS,
                    "加载 OpenXR 函数 {name:?} 失败"
                );
                f.unwrap()
            };

            let xr_get_system: pfn::GetSystem = unsafe { transmute(load(c"xrGetSystem")) };
            let xr_create_session: pfn::CreateSession =
                unsafe { transmute(load(c"xrCreateSession")) };
            let xr_begin_session: pfn::BeginSession = unsafe { transmute(load(c"xrBeginSession")) };
            let xr_destroy_session: pfn::DestroySession =
                unsafe { transmute(load(c"xrDestroySession")) };
            let xr_destroy_instance: pfn::DestroyInstance =
                unsafe { transmute(load(c"xrDestroyInstance")) };
            let xr_create_ref_space: pfn::CreateReferenceSpace =
                unsafe { transmute(load(c"xrCreateReferenceSpace")) };
            let xr_create_action_space: pfn::CreateActionSpace =
                unsafe { transmute(load(c"xrCreateActionSpace")) };
            let xr_locate_space: pfn::LocateSpace = unsafe { transmute(load(c"xrLocateSpace")) };
            let xr_destroy_space: pfn::DestroySpace = unsafe { transmute(load(c"xrDestroySpace")) };
            let xr_create_swapchain: pfn::CreateSwapchain =
                unsafe { transmute(load(c"xrCreateSwapchain")) };
            let xr_enum_sc_images: pfn::EnumerateSwapchainImages =
                unsafe { transmute(load(c"xrEnumerateSwapchainImages")) };
            let xr_acquire_sc: pfn::AcquireSwapchainImage =
                unsafe { transmute(load(c"xrAcquireSwapchainImage")) };
            let xr_wait_sc: pfn::WaitSwapchainImage =
                unsafe { transmute(load(c"xrWaitSwapchainImage")) };
            let xr_release_sc: pfn::ReleaseSwapchainImage =
                unsafe { transmute(load(c"xrReleaseSwapchainImage")) };
            let xr_destroy_sc: pfn::DestroySwapchain =
                unsafe { transmute(load(c"xrDestroySwapchain")) };
            let xr_wait_frame: pfn::WaitFrame = unsafe { transmute(load(c"xrWaitFrame")) };
            let xr_begin_frame: pfn::BeginFrame = unsafe { transmute(load(c"xrBeginFrame")) };
            let xr_end_frame: pfn::EndFrame = unsafe { transmute(load(c"xrEndFrame")) };
            let xr_locate_views: pfn::LocateViews = unsafe { transmute(load(c"xrLocateViews")) };
            let xr_string_to_path: pfn::StringToPath =
                unsafe { transmute(load(c"xrStringToPath")) };
            let xr_create_action_set: pfn::CreateActionSet =
                unsafe { transmute(load(c"xrCreateActionSet")) };
            let xr_create_action: pfn::CreateAction = unsafe { transmute(load(c"xrCreateAction")) };
            let xr_suggest_bindings: pfn::SuggestInteractionProfileBindings =
                unsafe { transmute(load(c"xrSuggestInteractionProfileBindings")) };
            let xr_attach_sets: pfn::AttachSessionActionSets =
                unsafe { transmute(load(c"xrAttachSessionActionSets")) };
            let xr_sync_actions: pfn::SyncActions = unsafe { transmute(load(c"xrSyncActions")) };
            let xr_get_bool: pfn::GetActionStateBoolean =
                unsafe { transmute(load(c"xrGetActionStateBoolean")) };
            let xr_get_float: pfn::GetActionStateFloat =
                unsafe { transmute(load(c"xrGetActionStateFloat")) };
            let xr_get_vec2: pfn::GetActionStateVector2f =
                unsafe { transmute(load(c"xrGetActionStateVector2f")) };
            let xr_get_pose: pfn::GetActionStatePose =
                unsafe { transmute(load(c"xrGetActionStatePose")) };
            let xr_create_hand_tracker: pfn::CreateHandTrackerEXT =
                unsafe { transmute(load(c"xrCreateHandTrackerEXT")) };
            let xr_locate_hand_joints: pfn::LocateHandJointsEXT =
                unsafe { transmute(load(c"xrLocateHandJointsEXT")) };
            let xr_destroy_hand_tracker: pfn::DestroyHandTrackerEXT =
                unsafe { transmute(load(c"xrDestroyHandTrackerEXT")) };

            let mut sys_id = SystemId::NULL;
            let sys_info = SystemGetInfo {
                ty: SystemGetInfo::TYPE,
                next: ptr::null(),
                form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
            };
            assert_eq!(
                unsafe { xr_get_system(inst, &raw const sys_info, &raw mut sys_id) },
                XrResult::SUCCESS
            );

            let mut sess = Session::NULL;
            let sess_ci = SessionCreateInfo {
                ty: SessionCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: SessionCreateFlags::EMPTY,
                system_id: sys_id,
            };
            assert_eq!(
                unsafe { xr_create_session(inst, &raw const sess_ci, &raw mut sess) },
                XrResult::SUCCESS
            );
            assert_eq!(state_rx.borrow().openxr_active_sessions, 1);

            let begin_info = SessionBeginInfo {
                ty: SessionBeginInfo::TYPE,
                next: ptr::null(),
                primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
            };
            assert_eq!(
                unsafe { xr_begin_session(sess, &raw const begin_info) },
                XrResult::SUCCESS
            );

            // 创建 LOCAL 与 VIEW ReferenceSpace
            let mut local_space = Space::NULL;
            let local_ci = ReferenceSpaceCreateInfo {
                ty: ReferenceSpaceCreateInfo::TYPE,
                next: ptr::null(),
                reference_space_type: ReferenceSpaceType::LOCAL,
                pose_in_reference_space: identity_xr_pose(),
            };
            assert_eq!(
                unsafe { xr_create_ref_space(sess, &raw const local_ci, &raw mut local_space) },
                XrResult::SUCCESS
            );

            let mut view_space = Space::NULL;
            let view_ci = ReferenceSpaceCreateInfo {
                ty: ReferenceSpaceCreateInfo::TYPE,
                next: ptr::null(),
                reference_space_type: ReferenceSpaceType::VIEW,
                pose_in_reference_space: identity_xr_pose(),
            };
            assert_eq!(
                unsafe { xr_create_ref_space(sess, &raw const view_ci, &raw mut view_space) },
                XrResult::SUCCESS
            );

            // 第 0 轮完整验证 26 关节手势追踪、眼动追踪与 6 套主流手柄 Profile
            if round == 0 {
                // 1) XR_EXT_hand_tracking 26 关节手势追踪
                let mut hand_tracker = HandTrackerEXT::NULL;
                let ht_ci = HandTrackerCreateInfoEXT {
                    ty: HandTrackerCreateInfoEXT::TYPE,
                    next: ptr::null(),
                    hand: HandEXT::LEFT,
                    hand_joint_set: openxr_sys::HandJointSetEXT::DEFAULT,
                };
                assert_eq!(
                    unsafe { xr_create_hand_tracker(sess, &raw const ht_ci, &raw mut hand_tracker) },
                    XrResult::SUCCESS
                );
                let mut joint_locs = [HandJointLocationEXT {
                    location_flags: SpaceLocationFlags::EMPTY,
                    pose: identity_xr_pose(),
                    radius: 0.0,
                }; HAND_JOINT_COUNT];
                let locate_info = HandJointsLocateInfoEXT {
                    ty: HandJointsLocateInfoEXT::TYPE,
                    next: ptr::null(),
                    base_space: local_space,
                    time: Time::from_nanos(sample_time.as_ns()),
                };
                let mut locs = HandJointLocationsEXT {
                    ty: HandJointLocationsEXT::TYPE,
                    next: ptr::null_mut(),
                    is_active: Bool32::from_raw(0),
                    joint_count: HAND_JOINT_COUNT as u32,
                    joint_locations: joint_locs.as_mut_ptr(),
                };
                assert_eq!(
                    unsafe { xr_locate_hand_joints(hand_tracker, &raw const locate_info, &raw mut locs) },
                    XrResult::SUCCESS
                );
                assert_eq!(locs.is_active.into_raw(), 1);
                assert!(
                    joint_locs
                        .iter()
                        .all(|j| j.location_flags.contains(SpaceLocationFlags::POSITION_TRACKED)
                            && (j.radius - 0.012).abs() < 1e-5)
                );
                assert_eq!(unsafe { xr_destroy_hand_tracker(hand_tracker) }, XrResult::SUCCESS);

                // 3) 6 套主流手柄 Profile + 眼动追踪 ActionSet
                let to_path = |s: &CStr| -> XrPath {
                    let mut p = XrPath::NULL;
                    assert_eq!(
                        unsafe { xr_string_to_path(inst, s.as_ptr(), &raw mut p) },
                        XrResult::SUCCESS
                    );
                    p
                };

                let mut action_set = ActionSet::NULL;
                let as_ci = ActionSetCreateInfo {
                    ty: ActionSetCreateInfo::TYPE,
                    next: ptr::null(),
                    action_set_name: fixed_cstr::<64>("joint_actions"),
                    localized_action_set_name: fixed_cstr::<128>("Joint Actions"),
                    priority: 0,
                };
                assert_eq!(
                    unsafe { xr_create_action_set(inst, &raw const as_ci, &raw mut action_set) },
                    XrResult::SUCCESS
                );

                let mk_action = |name: &str, ty: ActionType| -> Action {
                    let mut a = Action::NULL;
                    let ci = ActionCreateInfo {
                        ty: ActionCreateInfo::TYPE,
                        next: ptr::null(),
                        action_name: fixed_cstr::<64>(name),
                        action_type: ty,
                        count_subaction_paths: 0,
                        subaction_paths: ptr::null(),
                        localized_action_name: fixed_cstr::<128>(name),
                    };
                    assert_eq!(
                        unsafe { xr_create_action(action_set, &raw const ci, &raw mut a) },
                        XrResult::SUCCESS
                    );
                    a
                };

                let act_trigger = mk_action("trigger_val", ActionType::FLOAT_INPUT);
                let act_btn = mk_action("btn_click", ActionType::BOOLEAN_INPUT);
                let act_stick = mk_action("stick_vec2", ActionType::VECTOR2F_INPUT);
                let act_grip = mk_action("grip_pose", ActionType::POSE_INPUT);
                let act_eye = mk_action("eye_gaze", ActionType::POSE_INPUT);

                // 对全部 6 套主流手柄 Profile 提交绑定建议
                let six_profiles: [(&CStr, &CStr, &CStr, &CStr); 6] = [
                    (
                        c"/interaction_profiles/bytedance/pico4_controller",
                        c"/user/hand/left/input/trigger/value",
                        c"/user/hand/left/input/x/click",
                        c"/user/hand/left/input/thumbstick",
                    ),
                    (
                        c"/interaction_profiles/oculus/touch_controller",
                        c"/user/hand/left/input/trigger/value",
                        c"/user/hand/left/input/x/click",
                        c"/user/hand/left/input/thumbstick",
                    ),
                    (
                        c"/interaction_profiles/valve/index_controller",
                        c"/user/hand/left/input/trigger/value",
                        c"/user/hand/left/input/a/click",
                        c"/user/hand/left/input/thumbstick",
                    ),
                    (
                        c"/interaction_profiles/microsoft/motion_controller",
                        c"/user/hand/left/input/trigger/value",
                        c"/user/hand/left/input/menu/click",
                        c"/user/hand/left/input/thumbstick",
                    ),
                    (
                        c"/interaction_profiles/htc/vive_controller",
                        c"/user/hand/left/input/trigger/value",
                        c"/user/hand/left/input/menu/click",
                        c"/user/hand/left/input/trackpad",
                    ),
                    (
                        c"/interaction_profiles/khr/simple_controller",
                        c"/user/hand/left/input/select/click",
                        c"/user/hand/left/input/select/click",
                        c"/user/hand/left/input/grip/pose",
                    ),
                ];

                for (prof_c, trig_c, btn_c, stick_c) in six_profiles {
                    let mut bindings = vec![
                        ActionSuggestedBinding {
                            action: act_trigger,
                            binding: to_path(trig_c),
                        },
                        ActionSuggestedBinding {
                            action: act_btn,
                            binding: to_path(btn_c),
                        },
                        ActionSuggestedBinding {
                            action: act_grip,
                            binding: to_path(c"/user/hand/left/input/grip/pose"),
                        },
                    ];
                    if prof_c != c"/interaction_profiles/khr/simple_controller" {
                        bindings.push(ActionSuggestedBinding {
                            action: act_stick,
                            binding: to_path(stick_c),
                        });
                    }
                    let suggest = InteractionProfileSuggestedBinding {
                        ty: InteractionProfileSuggestedBinding::TYPE,
                        next: ptr::null(),
                        interaction_profile: to_path(prof_c),
                        count_suggested_bindings: bindings.len() as u32,
                        suggested_bindings: bindings.as_ptr(),
                    };
                    assert_eq!(
                        unsafe { xr_suggest_bindings(inst, &raw const suggest) },
                        XrResult::SUCCESS,
                        "Profile {prof_c:?} 绑定建议失败"
                    );
                }

                // 眼动追踪 Profile
                let eye_binding = [ActionSuggestedBinding {
                    action: act_eye,
                    binding: to_path(c"/user/eyes_ext/input/gaze_ext/pose"),
                }];
                let eye_suggest = InteractionProfileSuggestedBinding {
                    ty: InteractionProfileSuggestedBinding::TYPE,
                    next: ptr::null(),
                    interaction_profile: to_path(c"/interaction_profiles/ext/eye_gaze_interaction"),
                    count_suggested_bindings: 1,
                    suggested_bindings: eye_binding.as_ptr(),
                };
                assert_eq!(
                    unsafe { xr_suggest_bindings(inst, &raw const eye_suggest) },
                    XrResult::SUCCESS
                );

                let attach = SessionActionSetsAttachInfo {
                    ty: SessionActionSetsAttachInfo::TYPE,
                    next: ptr::null(),
                    count_action_sets: 1,
                    action_sets: &raw const action_set,
                };
                assert_eq!(
                    unsafe { xr_attach_sets(sess, &raw const attach) },
                    XrResult::SUCCESS
                );

                let active_set = ActiveActionSet {
                    action_set,
                    subaction_path: XrPath::NULL,
                };
                let sync_info = ActionsSyncInfo {
                    ty: ActionsSyncInfo::TYPE,
                    next: ptr::null(),
                    count_active_action_sets: 1,
                    active_action_sets: &raw const active_set,
                };
                assert_eq!(
                    unsafe { xr_sync_actions(sess, &raw const sync_info) },
                    XrResult::SUCCESS
                );

                let mut bool_st = ActionStateBoolean {
                    ty: ActionStateBoolean::TYPE,
                    next: ptr::null_mut(),
                    current_state: Bool32::from_raw(0),
                    changed_since_last_sync: Bool32::from_raw(0),
                    last_change_time: Time::from_nanos(0),
                    is_active: Bool32::from_raw(0),
                };
                let get_bool = ActionStateGetInfo {
                    ty: ActionStateGetInfo::TYPE,
                    next: ptr::null(),
                    action: act_btn,
                    subaction_path: XrPath::NULL,
                };
                assert_eq!(
                    unsafe { xr_get_bool(sess, &raw const get_bool, &raw mut bool_st) },
                    XrResult::SUCCESS
                );
                assert_eq!(bool_st.is_active.into_raw(), 1);
                assert_eq!(bool_st.current_state.into_raw(), 1);

                let mut flt_st = ActionStateFloat {
                    ty: ActionStateFloat::TYPE,
                    next: ptr::null_mut(),
                    current_state: 0.0,
                    changed_since_last_sync: Bool32::from_raw(0),
                    last_change_time: Time::from_nanos(0),
                    is_active: Bool32::from_raw(0),
                };
                let get_flt = ActionStateGetInfo {
                    ty: ActionStateGetInfo::TYPE,
                    next: ptr::null(),
                    action: act_trigger,
                    subaction_path: XrPath::NULL,
                };
                assert_eq!(
                    unsafe { xr_get_float(sess, &raw const get_flt, &raw mut flt_st) },
                    XrResult::SUCCESS
                );
                assert!((flt_st.current_state - 0.85).abs() < 1e-4);

                let mut v2_st = ActionStateVector2f {
                    ty: ActionStateVector2f::TYPE,
                    next: ptr::null_mut(),
                    current_state: openxr_sys::Vector2f { x: 0.0, y: 0.0 },
                    changed_since_last_sync: Bool32::from_raw(0),
                    last_change_time: Time::from_nanos(0),
                    is_active: Bool32::from_raw(0),
                };
                let get_v2 = ActionStateGetInfo {
                    ty: ActionStateGetInfo::TYPE,
                    next: ptr::null(),
                    action: act_stick,
                    subaction_path: XrPath::NULL,
                };
                assert_eq!(
                    unsafe { xr_get_vec2(sess, &raw const get_v2, &raw mut v2_st) },
                    XrResult::SUCCESS
                );
                assert!((v2_st.current_state.x - 0.6).abs() < 1e-4);
                assert!((v2_st.current_state.y - (-0.4)).abs() < 1e-4);

                let mut pose_st = ActionStatePose {
                    ty: ActionStatePose::TYPE,
                    next: ptr::null_mut(),
                    is_active: Bool32::from_raw(0),
                };
                let get_pose = ActionStateGetInfo {
                    ty: ActionStateGetInfo::TYPE,
                    next: ptr::null(),
                    action: act_grip,
                    subaction_path: XrPath::NULL,
                };
                assert_eq!(
                    unsafe { xr_get_pose(sess, &raw const get_pose, &raw mut pose_st) },
                    XrResult::SUCCESS
                );
                assert_eq!(pose_st.is_active.into_raw(), 1);

                // 验证眼动追踪空间定位与 EyeGazeSampleTimeEXT
                let mut eye_space = Space::NULL;
                let eye_sp_ci = ActionSpaceCreateInfo {
                    ty: ActionSpaceCreateInfo::TYPE,
                    next: ptr::null(),
                    action: act_eye,
                    subaction_path: XrPath::NULL,
                    pose_in_action_space: identity_xr_pose(),
                };
                assert_eq!(
                    unsafe { xr_create_action_space(sess, &raw const eye_sp_ci, &raw mut eye_space) },
                    XrResult::SUCCESS
                );
                let mut eye_time = EyeGazeSampleTimeEXT {
                    ty: EyeGazeSampleTimeEXT::TYPE,
                    next: ptr::null_mut(),
                    time: Time::from_nanos(0),
                };
                let mut eye_loc = SpaceLocation {
                    ty: SpaceLocation::TYPE,
                    next: (&raw mut eye_time).cast(),
                    location_flags: SpaceLocationFlags::EMPTY,
                    pose: identity_xr_pose(),
                };
                assert_eq!(
                    unsafe {
                        xr_locate_space(
                            eye_space,
                            local_space,
                            Time::from_nanos(sample_time.as_ns()),
                            &raw mut eye_loc,
                        )
                    },
                    XrResult::SUCCESS
                );
                assert!(eye_loc.location_flags.contains(SpaceLocationFlags::POSITION_TRACKED));
                assert_eq!(eye_time.time.as_nanos(), sample_time.as_ns());
                assert_eq!(unsafe { xr_destroy_space(eye_space) }, XrResult::SUCCESS);
            }

            // 创建 Swapchain（由 pico-agent 单向分配 3 图像 FD + 1 信号量 FD，经 SCM_RIGHTS 传入 libopenxr_pico.so）
            let mut swapchain = Swapchain::NULL;
            let sc_ci = SwapchainCreateInfo {
                ty: SwapchainCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: SwapchainCreateFlags::EMPTY,
                usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT | SwapchainUsageFlags::SAMPLED,
                format: 43, // VK_FORMAT_R8G8B8A8_SRGB
                sample_count: 1,
                width: 512,
                height: 512,
                face_count: 1,
                array_size: 1,
                mip_count: 1,
            };
            assert_eq!(
                unsafe { xr_create_swapchain(sess, &raw const sc_ci, &raw mut swapchain) },
                XrResult::SUCCESS
            );

            // 验证服务端确已持有 4 个 Swapchain FD（3 图像 + 1 信号量），且客户端枚举出 3 张图像句柄
            let (fd_tx, fd_rx) = oneshot::channel();
            rt_handle.block_on(async {
                control_tx
                    .send(RuntimeControlCommand::QueryHeldOpenXrFds(fd_tx))
                    .await
                    .unwrap();
            });
            assert_eq!(rt_handle.block_on(fd_rx).unwrap(), 4);

            let mut img_count = 0u32;
            assert_eq!(
                unsafe { xr_enum_sc_images(swapchain, 0, &raw mut img_count, ptr::null_mut()) },
                XrResult::SUCCESS
            );
            assert_eq!(img_count, 3);
            let mut vk_imgs = [SwapchainImageVulkanKHR {
                ty: SwapchainImageVulkanKHR::TYPE,
                next: ptr::null_mut(),
                image: 0,
            }; 3];
            assert_eq!(
                unsafe {
                    xr_enum_sc_images(
                        swapchain,
                        3,
                        &raw mut img_count,
                        vk_imgs.as_mut_ptr().cast::<SwapchainImageBaseHeader>(),
                    )
                },
                XrResult::SUCCESS
            );
            assert!(vk_imgs.iter().all(|i| i.image != 0));

            // 第 0 轮验证服务端非法槽位状态机错误被 libopenxr_pico.so 零吞错映射为 ERROR_CALL_ORDER_INVALID
            if round == 0 {
                let wait_info = SwapchainImageWaitInfo {
                    ty: SwapchainImageWaitInfo::TYPE,
                    next: ptr::null(),
                    timeout: openxr_sys::Duration::from_nanos(1_000_000),
                };
                assert_eq!(
                    unsafe { xr_wait_sc(swapchain, &raw const wait_info) },
                    XrResult::ERROR_CALL_ORDER_INVALID,
                    "未 Acquire 直接 Wait 必须零吞错映射为 ERROR_CALL_ORDER_INVALID"
                );
                assert_eq!(
                    unsafe { xr_release_sc(swapchain, ptr::null()) },
                    XrResult::ERROR_CALL_ORDER_INVALID,
                    "未 Acquire/Wait 直接 Release 必须零吞错映射为 ERROR_CALL_ORDER_INVALID"
                );
            }

            // 真实多帧四态循环：WaitFrame -> BeginFrame -> LocateViews & LocateSpace(同源 MonotonicNs + ±100ms 钳制) -> Acquire -> Wait -> Release -> EndFrame
            let frame_count = if round == 0 { 5 } else { 2 };
            for _ in 0..frame_count {
                let mut fs = FrameState {
                    ty: FrameState::TYPE,
                    next: ptr::null_mut(),
                    predicted_display_time: Time::from_nanos(0),
                    predicted_display_period: openxr_sys::Duration::from_nanos(0),
                    should_render: Bool32::from_raw(0),
                };
                assert_eq!(
                    unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs) },
                    XrResult::SUCCESS
                );
                assert_eq!(fs.should_render.into_raw(), 1);
                assert!(fs.predicted_display_time.as_nanos() > 0);
                assert_eq!(
                    unsafe { xr_begin_frame(sess, ptr::null()) },
                    XrResult::SUCCESS
                );

                // 直接将 xrWaitFrame 返回的同源 MonotonicNs 传入 xrLocateViews 与 xrLocateSpace
                let locate_views_info = ViewLocateInfo {
                    ty: ViewLocateInfo::TYPE,
                    next: ptr::null(),
                    view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
                    display_time: fs.predicted_display_time,
                    space: local_space,
                };
                let mut view_state = ViewState {
                    ty: ViewState::TYPE,
                    next: ptr::null_mut(),
                    view_state_flags: ViewStateFlags::EMPTY,
                };
                let mut view_count = 0u32;
                let mut views = [View {
                    ty: View::TYPE,
                    next: ptr::null_mut(),
                    pose: identity_xr_pose(),
                    fov: openxr_sys::Fovf {
                        angle_left: 0.0,
                        angle_right: 0.0,
                        angle_up: 0.0,
                        angle_down: 0.0,
                    },
                }; 2];
                assert_eq!(
                    unsafe {
                        xr_locate_views(
                            sess,
                            &raw const locate_views_info,
                            &raw mut view_state,
                            2,
                            &raw mut view_count,
                            views.as_mut_ptr(),
                        )
                    },
                    XrResult::SUCCESS
                );
                assert_eq!(view_count, 2);
                assert!(view_state.view_state_flags.contains(
                    ViewStateFlags::ORIENTATION_TRACKED | ViewStateFlags::POSITION_TRACKED
                ));

                // 校验同源 MonotonicNs 外推与 ±100ms 严格钳制（x0=1.0, vx=2.0 -> 5 秒后也只能钳制到 1.0 + 2.0*0.1 = 1.2）
                let mut vel = SpaceVelocity {
                    ty: SpaceVelocity::TYPE,
                    next: ptr::null_mut(),
                    velocity_flags: openxr_sys::SpaceVelocityFlags::EMPTY,
                    linear_velocity: XrVector3f {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                    },
                    angular_velocity: XrVector3f {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                    },
                };
                let mut loc = SpaceLocation {
                    ty: SpaceLocation::TYPE,
                    next: (&raw mut vel).cast(),
                    location_flags: SpaceLocationFlags::EMPTY,
                    pose: identity_xr_pose(),
                };
                assert_eq!(
                    unsafe {
                        xr_locate_space(
                            view_space,
                            local_space,
                            fs.predicted_display_time,
                            &raw mut loc,
                        )
                    },
                    XrResult::SUCCESS
                );
                assert!((loc.pose.position.x - 1.0).abs() < 1e-4);
                assert!((vel.linear_velocity.x - 2.0).abs() < 1e-4);

                let mut clamped_loc = SpaceLocation {
                    ty: SpaceLocation::TYPE,
                    next: ptr::null_mut(),
                    location_flags: SpaceLocationFlags::EMPTY,
                    pose: identity_xr_pose(),
                };
                let far_future = Time::from_nanos(sample_time.as_ns().saturating_add(5_000_000_000));
                assert_eq!(
                    unsafe { xr_locate_space(view_space, local_space, far_future, &raw mut clamped_loc) },
                    XrResult::SUCCESS
                );
                assert!(
                    (clamped_loc.pose.position.x - 1.0).abs() < 1e-4,
                    "M3：PC 侧严禁未来外推，+5s 查询必须保持原生位置 x=1.0，实际={}",
                    clamped_loc.pose.position.x
                );

                // Swapchain Acquire -> Wait -> Release -> EndFrame
                let mut slot_idx = u32::MAX;
                assert_eq!(
                    unsafe { xr_acquire_sc(swapchain, ptr::null(), &raw mut slot_idx) },
                    XrResult::SUCCESS
                );
                assert!(slot_idx < 3);

                let wait_info = SwapchainImageWaitInfo {
                    ty: SwapchainImageWaitInfo::TYPE,
                    next: ptr::null(),
                    timeout: openxr_sys::Duration::from_nanos(10_000_000),
                };
                assert_eq!(
                    unsafe { xr_wait_sc(swapchain, &raw const wait_info) },
                    XrResult::SUCCESS
                );
                assert_eq!(
                    unsafe { xr_release_sc(swapchain, ptr::null()) },
                    XrResult::SUCCESS
                );

                let proj_views = [
                    CompositionLayerProjectionView {
                        ty: CompositionLayerProjectionView::TYPE,
                        next: ptr::null(),
                        pose: views[0].pose,
                        fov: views[0].fov,
                        sub_image: SwapchainSubImage {
                            swapchain,
                            image_rect: Rect2Di {
                                offset: Offset2Di { x: 0, y: 0 },
                                extent: Extent2Di {
                                    width: 256,
                                    height: 512,
                                },
                            },
                            image_array_index: 0,
                        },
                    },
                    CompositionLayerProjectionView {
                        ty: CompositionLayerProjectionView::TYPE,
                        next: ptr::null(),
                        pose: views[1].pose,
                        fov: views[1].fov,
                        sub_image: SwapchainSubImage {
                            swapchain,
                            image_rect: Rect2Di {
                                offset: Offset2Di { x: 256, y: 0 },
                                extent: Extent2Di {
                                    width: 256,
                                    height: 512,
                                },
                            },
                            image_array_index: 0,
                        },
                    },
                ];
                let proj_layer = CompositionLayerProjection {
                    ty: CompositionLayerProjection::TYPE,
                    next: ptr::null(),
                    layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
                    space: local_space,
                    view_count: 2,
                    views: proj_views.as_ptr(),
                };
                let layer_ptr =
                    (&raw const proj_layer).cast::<CompositionLayerBaseHeader>();
                let end_info = FrameEndInfo {
                    ty: FrameEndInfo::TYPE,
                    next: ptr::null(),
                    display_time: fs.predicted_display_time,
                    environment_blend_mode: EnvironmentBlendMode::OPAQUE,
                    layer_count: 1,
                    layers: &raw const layer_ptr,
                };
                assert_eq!(
                    unsafe { xr_end_frame(sess, &raw const end_info) },
                    XrResult::SUCCESS
                );
            }

            // 第 0 轮验证 OpenXR 1.0 Section 10.3 标准丢帧（XR_FRAME_DISCARDED）与流水线 xrWaitFrame 状态机
            if round == 0 {
                let make_frame_state = || FrameState {
                    ty: FrameState::TYPE,
                    next: ptr::null_mut(),
                    predicted_display_time: Time::from_nanos(0),
                    predicted_display_period: openxr_sys::Duration::from_nanos(0),
                    should_render: Bool32::from_raw(0),
                };
                let wait_info = SwapchainImageWaitInfo {
                    ty: SwapchainImageWaitInfo::TYPE,
                    next: ptr::null(),
                    timeout: openxr_sys::Duration::from_nanos(10_000_000),
                };
                let submit_empty_end = |display_time: Time| {
                    let end_info = FrameEndInfo {
                        ty: FrameEndInfo::TYPE,
                        next: ptr::null(),
                        display_time,
                        environment_blend_mode: EnvironmentBlendMode::OPAQUE,
                        layer_count: 0,
                        layers: ptr::null(),
                    };
                    unsafe { xr_end_frame(sess, &raw const end_info) }
                };

                // 场景 A（丢帧）：WaitFrame(1) -> BeginFrame(1) [XR_SUCCESS] -> Acquire/Wait/Release
                // -> WaitFrame(2) [XR_SUCCESS] -> BeginFrame(2) [XR_FRAME_DISCARDED] -> EndFrame(2) [XR_SUCCESS]
                let mut fs1 = make_frame_state();
                assert_eq!(
                    unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs1) },
                    XrResult::SUCCESS
                );
                // 连续两次 WaitFrame（中间未调用 BeginFrame）必须返回 ERROR_CALL_ORDER_INVALID
                let mut fs_dup = make_frame_state();
                assert_eq!(
                    unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs_dup) },
                    XrResult::ERROR_CALL_ORDER_INVALID
                );
                assert_eq!(
                    unsafe { xr_begin_frame(sess, ptr::null()) },
                    XrResult::SUCCESS
                );
                let mut discarded_slot = u32::MAX;
                assert_eq!(
                    unsafe { xr_acquire_sc(swapchain, ptr::null(), &raw mut discarded_slot) },
                    XrResult::SUCCESS
                );
                assert_eq!(
                    unsafe { xr_wait_sc(swapchain, &raw const wait_info) },
                    XrResult::SUCCESS
                );
                assert_eq!(
                    unsafe { xr_release_sc(swapchain, ptr::null()) },
                    XrResult::SUCCESS
                );

                // 上一帧未 EndFrame 时合法调用下一帧 WaitFrame(2)，再 BeginFrame(2) 触发 XR_FRAME_DISCARDED
                let mut fs2 = make_frame_state();
                assert_eq!(
                    unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs2) },
                    XrResult::SUCCESS
                );
                assert_eq!(
                    unsafe { xr_begin_frame(sess, ptr::null()) },
                    XrResult::FRAME_DISCARDED,
                    "未调用 EndFrame(1) 即再次 BeginFrame(2) 必须返回 XR_FRAME_DISCARDED"
                );
                assert_eq!(submit_empty_end(fs2.predicted_display_time), XrResult::SUCCESS);

                // 丢帧后继续跑 4 帧完整 Acquire/Wait/Release/EndFrame，验证 Swapchain 槽位零死锁
                for _ in 0..4 {
                    let mut fs_next = make_frame_state();
                    assert_eq!(
                        unsafe { xr_wait_frame(sess, ptr::null(), &raw mut fs_next) },
                        XrResult::SUCCESS
                    );
                    assert_eq!(
                        unsafe { xr_begin_frame(sess, ptr::null()) },
                        XrResult::SUCCESS
                    );
                    let mut slot_next = u32::MAX;
                    assert_eq!(
                        unsafe { xr_acquire_sc(swapchain, ptr::null(), &raw mut slot_next) },
                        XrResult::SUCCESS
                    );
                    assert_eq!(
                        unsafe { xr_wait_sc(swapchain, &raw const wait_info) },
                        XrResult::SUCCESS
                    );
                    assert_eq!(
                        unsafe { xr_release_sc(swapchain, ptr::null()) },
                        XrResult::SUCCESS
                    );
                    let proj_views = [
                        CompositionLayerProjectionView {
                            ty: CompositionLayerProjectionView::TYPE,
                            next: ptr::null(),
                            pose: identity_xr_pose(),
                            fov: openxr_sys::Fovf {
                                angle_left: -0.8,
                                angle_right: 0.8,
                                angle_up: 0.8,
                                angle_down: -0.8,
                            },
                            sub_image: SwapchainSubImage {
                                swapchain,
                                image_rect: Rect2Di {
                                    offset: Offset2Di { x: 0, y: 0 },
                                    extent: Extent2Di {
                                        width: 256,
                                        height: 512,
                                    },
                                },
                                image_array_index: 0,
                            },
                        },
                        CompositionLayerProjectionView {
                            ty: CompositionLayerProjectionView::TYPE,
                            next: ptr::null(),
                            pose: identity_xr_pose(),
                            fov: openxr_sys::Fovf {
                                angle_left: -0.8,
                                angle_right: 0.8,
                                angle_up: 0.8,
                                angle_down: -0.8,
                            },
                            sub_image: SwapchainSubImage {
                                swapchain,
                                image_rect: Rect2Di {
                                    offset: Offset2Di { x: 256, y: 0 },
                                    extent: Extent2Di {
                                        width: 256,
                                        height: 512,
                                    },
                                },
                                image_array_index: 0,
                            },
                        },
                    ];
                    let proj_layer = CompositionLayerProjection {
                        ty: CompositionLayerProjection::TYPE,
                        next: ptr::null(),
                        layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
                        space: local_space,
                        view_count: 2,
                        views: proj_views.as_ptr(),
                    };
                    let layer_ptr = (&raw const proj_layer).cast::<CompositionLayerBaseHeader>();
                    let end_info = FrameEndInfo {
                        ty: FrameEndInfo::TYPE,
                        next: ptr::null(),
                        display_time: fs_next.predicted_display_time,
                        environment_blend_mode: EnvironmentBlendMode::OPAQUE,
                        layer_count: 1,
                        layers: &raw const layer_ptr,
                    };
                    assert_eq!(
                        unsafe { xr_end_frame(sess, &raw const end_info) },
                        XrResult::SUCCESS
                    );
                }

                // 场景 B（流水线顺序）：WaitFrame(1) -> BeginFrame(1) [XR_SUCCESS] -> WaitFrame(2) [XR_SUCCESS]
                // -> EndFrame(1) [XR_SUCCESS] -> BeginFrame(2) [XR_SUCCESS] -> EndFrame(2) [XR_SUCCESS]
                let mut pipe_fs1 = make_frame_state();
                assert_eq!(
                    unsafe { xr_wait_frame(sess, ptr::null(), &raw mut pipe_fs1) },
                    XrResult::SUCCESS
                );
                assert_eq!(
                    unsafe { xr_begin_frame(sess, ptr::null()) },
                    XrResult::SUCCESS
                );
                let mut pipe_fs2 = make_frame_state();
                assert_eq!(
                    unsafe { xr_wait_frame(sess, ptr::null(), &raw mut pipe_fs2) },
                    XrResult::SUCCESS
                );
                assert_eq!(
                    submit_empty_end(pipe_fs1.predicted_display_time),
                    XrResult::SUCCESS
                );
                assert_eq!(
                    unsafe { xr_begin_frame(sess, ptr::null()) },
                    XrResult::SUCCESS,
                    "EndFrame(1) 绝不能清掉已完成的 WaitFrame(2)，BeginFrame(2) 必须返回 XR_SUCCESS"
                );
                assert_eq!(
                    submit_empty_end(pipe_fs2.predicted_display_time),
                    XrResult::SUCCESS
                );
            }

            assert_eq!(unsafe { xr_destroy_sc(swapchain) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_space(view_space) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_space(local_space) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_session(sess) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_instance(inst) }, XrResult::SUCCESS);

            // 等待服务端断开清理完成并确认零残留服务端 FD 与零会话
            rt_handle.block_on(async {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let (tx, rx) = oneshot::channel();
                        control_tx
                            .send(RuntimeControlCommand::QueryHeldOpenXrFds(tx))
                            .await
                            .unwrap();
                        if rx.await.unwrap() == 0 && state_rx.borrow().openxr_active_sessions == 0 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                })
                .await
                .expect("销毁后服务端必须释放全部 Swapchain FD 与 OpenXR 会话");
            });
        }

        // 多轮创建销毁完成后：严格核对 /proc/self/fd 客户+服务端零 FD 泄漏
        assert_eq!(
            count_fds_matching("pico-swapchain-"),
            0,
            "存在未释放的 pico-swapchain memfd 泄漏"
        );
        // 等待后台 spawn_blocking 客户端服务线程退出关闭 peer UnixStream
        std::thread::sleep(Duration::from_millis(50));
        let after_total_fds = count_total_open_fds();
        assert_eq!(
            after_total_fds, baseline_total_fds,
            "多轮 OpenXR Swapchain/Session/Instance 生命周期后 /proc/self/fd 总数必须严格回落至基线（before={baseline_total_fds}, after={after_total_fds}）"
        );

        drop(lib);

        // 恢复环境变量
        unsafe {
            match prev_runtime_dir {
                Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
                None => std::env::remove_var(ENV_RUNTIME_DIR),
            }
            if let Some(v) = prev_oxr_sock {
                std::env::set_var("PICO_OPENXR_SOCKET", v);
            }
        }
    })
    .await
    .unwrap();

    drop(grant);
    agent.shutdown().await;
}

// =============================================================================
// 联合场景 3：本机 HostCapabilities 动态探测、PipeWire 48kHz 世代门禁与 Wayland 剪贴板 4-MIME 防回环
// =============================================================================

#[tokio::test]
async fn joint_local_capabilities_pipewire_gate_and_wayland_clipboard_boundaries() {
    let _serial = joint_lock().lock().await;

    // 1) 本机运行时动态探测 HostCapabilities（不硬编码显卡型号或合成器名，不创建任何 systemd 单元）
    let caps = probe_host_capabilities();
    let json = serde_json::to_string(&caps).unwrap();
    assert!(json.contains("video_and_memory"));
    assert!(json.contains("desktop_portal"));
    assert!(json.contains("direct_display"));

    // 2) PipeWire 48kHz / 2ch / S16LE 格式 Pod 与 MediaSessionGate 世代门禁（不向宿主外放噪音）
    let pod = build_pipewire_48khz_s16le_pod().unwrap();
    assert!(!pod.is_empty());

    let gate = Arc::new(MediaSessionGate::new());
    let writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let stops = Arc::new(Mutex::new(0u32));
    let mut audio = AudioBridge::new(
        Box::new(ProbeAudioBackend {
            virtual_mic_writes: Arc::clone(&writes),
            stop_count: Arc::clone(&stops),
        }),
        Arc::clone(&gate),
    );
    let pcm_10ms = vec![0x5Au8; AUDIO_PCM_10MS_BYTES];

    // 未授权拦截
    assert_eq!(
        audio.ingest_headset_mic_pcm(1, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert!(audio.process_pc_downlink_capture(1, &pcm_10ms).is_empty());
    assert!(writes.lock().unwrap().is_empty());

    // 授权后放行，撤销后立即拦截并停流
    let grant = gate.grant();
    let gen_id = grant.generation();
    audio.set_streaming_active(true, None);
    assert_eq!(
        audio.ingest_headset_mic_pcm(gen_id, &pcm_10ms).unwrap(),
        AudioGateDecision::Allowed
    );
    assert_eq!(
        audio.process_pc_downlink_capture(gen_id, &pcm_10ms).len(),
        1
    );
    assert_eq!(writes.lock().unwrap().len(), 1);

    drop(grant);
    assert_eq!(
        audio.ingest_headset_mic_pcm(gen_id, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert!(
        audio
            .process_pc_downlink_capture(gen_id, &pcm_10ms)
            .is_empty()
    );
    assert!(*stops.lock().unwrap() >= 1);

    // 3) Wayland 剪贴板 4-MIME 优先级与防回环边界（注入内存探针，不污染宿主机真实剪贴板）
    let written = Arc::new(Mutex::new(Vec::<NormalizedClipboard>::new()));
    let next_candidates = Arc::new(Mutex::new(Vec::<RawClipboardCandidate>::new()));
    let mut clip = ClipboardSyncController::new(
        Box::new(ProbeClipboardBackend {
            written: Arc::clone(&written),
            next_candidates: Arc::clone(&next_candidates),
        }),
        Arc::clone(&gate),
    );
    clip.set_enabled(true);

    let grant2 = gate.grant();
    let gen2 = grant2.generation();

    let remote_html = NormalizedClipboard {
        kind: ClipboardMimeKind::TextHtml,
        plain_text: "hello".to_owned(),
        data: b"<b>hello</b>".to_vec(),
    };
    let wire_ev = remote_html.to_wire_event().unwrap();
    assert_eq!(
        clip.on_remote_event(gen2, &wire_ev).unwrap(),
        RemoteClipboardOutcome::Applied
    );
    assert_eq!(written.lock().unwrap().len(), 1);

    // 模拟 Wayland 回调读回刚才由远端写入的内容 -> 必须严格抑制回环，绝不回发
    *next_candidates.lock().unwrap() = vec![
        RawClipboardCandidate {
            raw_mime: "text/html".to_owned(),
            plain_text: "hello".to_owned(),
            payload_bytes: b"<b>hello</b>".to_vec(),
        },
        RawClipboardCandidate {
            raw_mime: "text/plain;charset=utf-8".to_owned(),
            plain_text: "hello".to_owned(),
            payload_bytes: Vec::new(),
        },
    ];
    assert_eq!(
        clip.poll_local_change(gen2).unwrap(),
        LocalClipboardOutcome::SuppressedLoopback
    );
    assert_eq!(clip.suppressed_loopback_count(), 1);

    // 本地产生真实新内容（PNG 优先于纯文本）-> 允许发出
    *next_candidates.lock().unwrap() = vec![
        RawClipboardCandidate {
            raw_mime: "text/plain".to_owned(),
            plain_text: "fallback".to_owned(),
            payload_bytes: Vec::new(),
        },
        RawClipboardCandidate {
            raw_mime: "image/png".to_owned(),
            plain_text: String::new(),
            payload_bytes: vec![0x89, 0x50, 0x4E, 0x47],
        },
    ];
    let emitted = clip.poll_local_change(gen2).unwrap();
    assert!(matches!(emitted, LocalClipboardOutcome::EmitToPeer(_)));

    // 撤销授权后立即拦截
    drop(grant2);
    assert_eq!(
        clip.poll_local_change(gen2).unwrap(),
        LocalClipboardOutcome::Blocked
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joint_container_isolated_xdg_runtime_dir_falls_back_to_xdg_state_home_openxr_sock_and_pool()
 {
    use openxr_sys::{
        CompositionLayerFlags, Fovf, FrameBeginInfo, FrameWaitInfo, SwapchainImageAcquireInfo,
        SwapchainImageReleaseInfo,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    let _serial = joint_lock().lock().await;

    let cdylib_path = locate_or_build_cdylib();
    let tmp = tempfile::tempdir().unwrap();
    let host_run_parent = tmp.path().join("host-run");
    fs::create_dir_all(&host_run_parent).unwrap();
    let runtime_paths = RuntimePaths::from_dir(host_run_parent.join("pico-rs"));
    let state_home = tmp.path().join("shared-state");
    let state_paths = RuntimePaths::from_dir(state_home.join("pico-rs"));
    let isolated_container_xdg_run = tmp.path().join("container-empty-run");
    fs::create_dir_all(&isolated_container_xdg_run).unwrap();

    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.openxr_state_paths = Some(state_paths.clone());
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_auto_virtual_display_probe = false;
    cfg.enable_host_input_capture = false;
    cfg.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg.swapchain_alloc_mode = SwapchainAllocMode::MetadataOnly { slot_count: 1 };
    cfg.frame_consume_mode = FrameConsumeMode::Deferred;
    cfg.shm_name = format!("pico-container-fallback-{}", std::process::id());

    let agent = start_agent_runtime(cfg).await.unwrap();
    assert!(runtime_paths.openxr_socket().exists());
    assert_eq!(
        agent.openxr_state_socket.as_deref(),
        Some(state_paths.openxr_socket().as_path())
    );
    assert!(state_paths.openxr_socket().exists());
    let state_dir_mode = fs::metadata(state_paths.base_dir())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        state_dir_mode, 0o700,
        "$XDG_STATE_HOME/pico-rs 目录权限必须严格为 0700"
    );

    let grant = agent.media_gate.grant();
    let sample_time = MonotonicNs::now();
    let pose_frame = PoseFrameData {
        sample_time,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 0.42,
                    y: 1.68,
                    z: -0.77,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: 0x0F,
        },
        ..PoseFrameData::default()
    };
    agent
        .shm_writer
        .publish_pose(grant.generation(), &pose_frame);

    let state_home_for_oxr = state_home.clone();
    let container_run_for_oxr = isolated_container_xdg_run.clone();
    let agent_state_rx = agent.state_rx.clone();

    tokio::task::spawn_blocking(move || {
        let prev_oxr_sock = std::env::var_os("PICO_OPENXR_SOCKET");
        let prev_pico_run = std::env::var_os(ENV_RUNTIME_DIR);
        let prev_xdg_run = std::env::var_os("XDG_RUNTIME_DIR");
        let prev_pico_state = std::env::var_os(pico_ipc::runtime_dir::ENV_STATE_DIR);
        let prev_xdg_state = std::env::var_os("XDG_STATE_HOME");

        // 模拟 Steam Pressure Vessel 容器：主 XDG_RUNTIME_DIR 被隔离为空目录，仅共享 XDG_STATE_HOME
        // SAFETY: 持有 `JOINT_LOCK` 互斥，测试进程内独占修改环境变量并在结束前恢复。
        unsafe {
            std::env::remove_var("PICO_OPENXR_SOCKET");
            std::env::remove_var(ENV_RUNTIME_DIR);
            std::env::remove_var(pico_ipc::runtime_dir::ENV_STATE_DIR);
            std::env::set_var("XDG_RUNTIME_DIR", &container_run_for_oxr);
            std::env::set_var("XDG_STATE_HOME", &state_home_for_oxr);
        }

        let test_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let lib = unsafe { libloading::Library::new(&cdylib_path) }
                .expect("libloading 加载真实 libopenxr_pico.so 失败");
            let negotiate: libloading::Symbol<'_, pfn::NegotiateLoaderRuntimeInterface> = unsafe {
                lib.get(b"xrNegotiateLoaderRuntimeInterface\0")
                    .expect("缺少 xrNegotiateLoaderRuntimeInterface")
            };

            let loader_info = NegotiateLoaderInfo {
                struct_type: NegotiateLoaderInfo::TYPE,
                struct_version: NegotiateLoaderInfo::VERSION,
                struct_size: size_of::<NegotiateLoaderInfo>(),
                min_interface_version: 1,
                max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
                min_api_version: Version::new(1, 0, 0),
                max_api_version: Version::new(1, 1, 0xFFFF),
            };
            let mut rt_req = NegotiateRuntimeRequest {
                struct_type: NegotiateRuntimeRequest::TYPE,
                struct_version: NegotiateRuntimeRequest::VERSION,
                struct_size: size_of::<NegotiateRuntimeRequest>(),
                runtime_interface_version: 0,
                runtime_api_version: Version::new(0, 0, 0),
                get_instance_proc_addr: None,
            };
            assert_eq!(
                unsafe { negotiate(&raw const loader_info, &raw mut rt_req) },
                XrResult::SUCCESS
            );
            let gipa = rt_req.get_instance_proc_addr.unwrap();

            let mut create_inst_raw: Option<pfn::VoidFunction> = None;
            assert_eq!(
                unsafe {
                    gipa(
                        Instance::NULL,
                        c"xrCreateInstance".as_ptr(),
                        &raw mut create_inst_raw,
                    )
                },
                XrResult::SUCCESS
            );
            let xr_create_instance: pfn::CreateInstance =
                unsafe { transmute(create_inst_raw.unwrap()) };

            let ext_names = [c"XR_MND_headless".as_ptr()];
            let inst_ci = InstanceCreateInfo {
                ty: InstanceCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: InstanceCreateFlags::EMPTY,
                application_info: ApplicationInfo {
                    application_name: fixed_cstr::<128>("steam-container-fallback"),
                    application_version: 1,
                    engine_name: fixed_cstr::<128>("pico-rs"),
                    engine_version: 2,
                    api_version: Version::new(1, 0, 0),
                },
                enabled_api_layer_count: 0,
                enabled_api_layer_names: ptr::null(),
                enabled_extension_count: ext_names.len() as u32,
                enabled_extension_names: ext_names.as_ptr(),
            };
            let mut inst = Instance::NULL;
            assert_eq!(
                unsafe { xr_create_instance(&raw const inst_ci, &raw mut inst) },
                XrResult::SUCCESS,
                "隔离 XDG_RUNTIME_DIR 下应自动回退连接 $XDG_STATE_HOME/pico-rs/openxr.sock"
            );

            let load = |name: &CStr| -> pfn::VoidFunction {
                let mut f: Option<pfn::VoidFunction> = None;
                assert_eq!(
                    unsafe { gipa(inst, name.as_ptr(), &raw mut f) },
                    XrResult::SUCCESS
                );
                f.unwrap()
            };
            let xr_get_system: pfn::GetSystem = unsafe { transmute(load(c"xrGetSystem")) };
            let xr_create_session: pfn::CreateSession =
                unsafe { transmute(load(c"xrCreateSession")) };
            let xr_begin_session: pfn::BeginSession = unsafe { transmute(load(c"xrBeginSession")) };
            let xr_create_ref_space: pfn::CreateReferenceSpace =
                unsafe { transmute(load(c"xrCreateReferenceSpace")) };
            let xr_locate_space: pfn::LocateSpace = unsafe { transmute(load(c"xrLocateSpace")) };
            let xr_destroy_space: pfn::DestroySpace = unsafe { transmute(load(c"xrDestroySpace")) };
            let xr_create_swapchain: pfn::CreateSwapchain =
                unsafe { transmute(load(c"xrCreateSwapchain")) };
            let xr_acquire_sc: pfn::AcquireSwapchainImage =
                unsafe { transmute(load(c"xrAcquireSwapchainImage")) };
            let xr_wait_sc: pfn::WaitSwapchainImage =
                unsafe { transmute(load(c"xrWaitSwapchainImage")) };
            let xr_release_sc: pfn::ReleaseSwapchainImage =
                unsafe { transmute(load(c"xrReleaseSwapchainImage")) };
            let xr_destroy_sc: pfn::DestroySwapchain =
                unsafe { transmute(load(c"xrDestroySwapchain")) };
            let xr_wait_frame: pfn::WaitFrame = unsafe { transmute(load(c"xrWaitFrame")) };
            let xr_begin_frame: pfn::BeginFrame = unsafe { transmute(load(c"xrBeginFrame")) };
            let xr_end_frame: pfn::EndFrame = unsafe { transmute(load(c"xrEndFrame")) };
            let xr_destroy_session: pfn::DestroySession =
                unsafe { transmute(load(c"xrDestroySession")) };
            let xr_destroy_instance: pfn::DestroyInstance =
                unsafe { transmute(load(c"xrDestroyInstance")) };

            let sys_info = SystemGetInfo {
                ty: SystemGetInfo::TYPE,
                next: ptr::null(),
                form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
            };
            let mut sys_id = SystemId::NULL;
            assert_eq!(
                unsafe { xr_get_system(inst, &raw const sys_info, &raw mut sys_id) },
                XrResult::SUCCESS
            );

            let sess_ci = SessionCreateInfo {
                ty: SessionCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: SessionCreateFlags::EMPTY,
                system_id: sys_id,
            };
            let mut session = Session::NULL;
            assert_eq!(
                unsafe { xr_create_session(inst, &raw const sess_ci, &raw mut session) },
                XrResult::SUCCESS
            );
            assert_eq!(agent_state_rx.borrow().openxr_active_sessions, 1);

            let begin_info = SessionBeginInfo {
                ty: SessionBeginInfo::TYPE,
                next: ptr::null(),
                primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
            };
            assert_eq!(
                unsafe { xr_begin_session(session, &raw const begin_info) },
                XrResult::SUCCESS
            );

            // 验证经 state openxr.sock 下发的 PICOTRK2 SHM 位姿直通正常
            let mut stage = Space::NULL;
            let mut view_space = Space::NULL;
            let stage_ci = ReferenceSpaceCreateInfo {
                ty: ReferenceSpaceCreateInfo::TYPE,
                next: ptr::null(),
                reference_space_type: ReferenceSpaceType::STAGE,
                pose_in_reference_space: identity_xr_pose(),
            };
            let view_ci = ReferenceSpaceCreateInfo {
                ty: ReferenceSpaceCreateInfo::TYPE,
                next: ptr::null(),
                reference_space_type: ReferenceSpaceType::VIEW,
                pose_in_reference_space: identity_xr_pose(),
            };
            assert_eq!(
                unsafe { xr_create_ref_space(session, &raw const stage_ci, &raw mut stage) },
                XrResult::SUCCESS
            );
            assert_eq!(
                unsafe { xr_create_ref_space(session, &raw const view_ci, &raw mut view_space) },
                XrResult::SUCCESS
            );
            let mut loc = SpaceLocation {
                ty: SpaceLocation::TYPE,
                next: ptr::null_mut(),
                location_flags: SpaceLocationFlags::EMPTY,
                pose: identity_xr_pose(),
            };
            assert_eq!(
                unsafe {
                    xr_locate_space(
                        view_space,
                        stage,
                        Time::from_nanos(sample_time.as_ns()),
                        &raw mut loc,
                    )
                },
                XrResult::SUCCESS
            );
            assert!((loc.pose.position.x - 0.42).abs() < 1e-4);
            assert!((loc.pose.position.y - 1.68).abs() < 1e-4);
            assert!((loc.pose.position.z + 0.77).abs() < 1e-4);

            // 锁定单槽位至 InFlightConsumer，使线程 A 阻塞在 xrWaitSwapchainImage（占用主连接），
            // 同时线程 B 并发调用 xrWaitFrame，迫使 RenderIpcPool 经回退 state openxr.sock 建立附加连接！
            let sc_ci = SwapchainCreateInfo {
                ty: SwapchainCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: SwapchainCreateFlags::EMPTY,
                usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT,
                format: 43,
                sample_count: 1,
                width: 64,
                height: 64,
                face_count: 1,
                array_size: 1,
                mip_count: 1,
            };
            let mut sc = Swapchain::NULL;
            assert_eq!(
                unsafe { xr_create_swapchain(session, &raw const sc_ci, &raw mut sc) },
                XrResult::SUCCESS
            );
            let acq_info = SwapchainImageAcquireInfo {
                ty: SwapchainImageAcquireInfo::TYPE,
                next: ptr::null(),
            };
            let mut idx0 = 99u32;
            assert_eq!(
                unsafe { xr_acquire_sc(sc, &raw const acq_info, &raw mut idx0) },
                XrResult::SUCCESS
            );
            let wait_now = SwapchainImageWaitInfo {
                ty: SwapchainImageWaitInfo::TYPE,
                next: ptr::null(),
                timeout: openxr_sys::Duration::from_nanos(10_000_000),
            };
            assert_eq!(unsafe { xr_wait_sc(sc, &raw const wait_now) }, XrResult::SUCCESS);
            let rel_info = SwapchainImageReleaseInfo {
                ty: SwapchainImageReleaseInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(unsafe { xr_release_sc(sc, &raw const rel_info) }, XrResult::SUCCESS);

            let wait_frame_info = FrameWaitInfo {
                ty: FrameWaitInfo::TYPE,
                next: ptr::null(),
            };
            let mut frame_state = FrameState {
                ty: FrameState::TYPE,
                next: ptr::null_mut(),
                predicted_display_time: Time::from_nanos(0),
                predicted_display_period: openxr_sys::Duration::from_nanos(0),
                should_render: openxr_sys::FALSE,
            };
            assert_eq!(
                unsafe { xr_wait_frame(session, &raw const wait_frame_info, &raw mut frame_state) },
                XrResult::SUCCESS
            );
            let begin_frame_info = FrameBeginInfo {
                ty: FrameBeginInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_begin_frame(session, &raw const begin_frame_info) },
                XrResult::SUCCESS
            );
            let sub_img = SwapchainSubImage {
                swapchain: sc,
                image_rect: Rect2Di {
                    offset: Offset2Di { x: 0, y: 0 },
                    extent: Extent2Di {
                        width: 64,
                        height: 64,
                    },
                },
                image_array_index: 0,
            };
            let view = CompositionLayerProjectionView {
                ty: CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: identity_xr_pose(),
                fov: Fovf {
                    angle_left: -0.7,
                    angle_right: 0.7,
                    angle_up: 0.7,
                    angle_down: -0.7,
                },
                sub_image: sub_img,
            };
            let views = [view, view];
            let proj_layer = CompositionLayerProjection {
                ty: CompositionLayerProjection::TYPE,
                next: ptr::null(),
                layer_flags: CompositionLayerFlags::EMPTY,
                space: stage,
                view_count: 2,
                views: views.as_ptr(),
            };
            let layer_ptrs = [&raw const proj_layer as *const CompositionLayerBaseHeader];
            let end_frame_info = FrameEndInfo {
                ty: FrameEndInfo::TYPE,
                next: ptr::null(),
                display_time: frame_state.predicted_display_time,
                environment_blend_mode: EnvironmentBlendMode::OPAQUE,
                layer_count: 1,
                layers: layer_ptrs.as_ptr(),
            };
            assert_eq!(
                unsafe { xr_end_frame(session, &raw const end_frame_info) },
                XrResult::SUCCESS
            );

            // 再次 acquire 唯一槽位（处于 InFlightConsumer），然后线程 A 阻塞等待 300ms 占用主连接
            let mut idx1 = 99u32;
            assert_eq!(
                unsafe { xr_acquire_sc(sc, &raw const acq_info, &raw mut idx1) },
                XrResult::SUCCESS
            );
            let sc_raw = sc.into_raw();
            let waiter = std::thread::spawn(move || {
                let sc_h = Swapchain::from_raw(sc_raw);
                let wait_block = SwapchainImageWaitInfo {
                    ty: SwapchainImageWaitInfo::TYPE,
                    next: ptr::null(),
                    timeout: openxr_sys::Duration::from_nanos(300_000_000),
                };
                unsafe { xr_wait_sc(sc_h, &raw const wait_block) }
            });
            std::thread::sleep(Duration::from_millis(40));

            // 此时主连接正在阻塞等待，并发调用 xrWaitFrame 必然触发 RenderIpcPool 经回退 state openxr.sock 建立附加连接并归属同一逻辑 client_id！
            let mut concurrent_state = FrameState {
                ty: FrameState::TYPE,
                next: ptr::null_mut(),
                predicted_display_time: Time::from_nanos(0),
                predicted_display_period: openxr_sys::Duration::from_nanos(0),
                should_render: openxr_sys::FALSE,
            };
            let t0 = Instant::now();
            assert_eq!(
                unsafe {
                    xr_wait_frame(
                        session,
                        &raw const wait_frame_info,
                        &raw mut concurrent_state,
                    )
                },
                XrResult::SUCCESS,
                "RenderIpcPool 附加连接池必须在仅 XDG_STATE_HOME 回退 socket 可达时正常建连并复用同一逻辑会话"
            );
            assert!(
                t0.elapsed() < Duration::from_millis(200),
                "附加连接并发 RPC 不应被主连接的 300ms xrWaitSwapchainImage 阻塞，实际耗时={:?}",
                t0.elapsed()
            );
            assert_eq!(waiter.join().unwrap(), XrResult::TIMEOUT_EXPIRED);

            assert_eq!(unsafe { xr_destroy_sc(sc) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_space(view_space) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_space(stage) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_session(session) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_instance(inst) }, XrResult::SUCCESS);
        }));

        // SAFETY: 恢复测试前环境变量。
        unsafe {
            match prev_oxr_sock {
                Some(v) => std::env::set_var("PICO_OPENXR_SOCKET", v),
                None => std::env::remove_var("PICO_OPENXR_SOCKET"),
            }
            match prev_pico_run {
                Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
                None => std::env::remove_var(ENV_RUNTIME_DIR),
            }
            match prev_xdg_run {
                Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
            match prev_pico_state {
                Some(v) => std::env::set_var(pico_ipc::runtime_dir::ENV_STATE_DIR, v),
                None => std::env::remove_var(pico_ipc::runtime_dir::ENV_STATE_DIR),
            }
            match prev_xdg_state {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
        }

        if let Err(payload) = test_res {
            std::panic::resume_unwind(payload);
        }
    })
    .await
    .unwrap();

    drop(grant);
    agent.shutdown().await;
    assert!(
        !runtime_paths.openxr_socket().exists(),
        "停服时必须清理主 runtime openxr.sock"
    );
    assert!(
        !state_paths.openxr_socket().exists(),
        "停服时必须同步清理 $XDG_STATE_HOME/pico-rs/openxr.sock"
    );
}
