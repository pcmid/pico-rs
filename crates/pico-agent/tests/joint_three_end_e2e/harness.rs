use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::BytesMut;
use pico_agent::audio::{AudioError, AudioIoBackend};
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::connection_slot::VirtualDisplayCleanup;
use pico_agent::gui_ipc::{read_control_frame, write_control_frame};
use pico_agent::openxr_runtime::{OpenXrSwitchError, OpenXrSwitchValidator};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_ipc::control::{
    ControlClientMessage, ControlHandshake, ControlServerMessage, DiagnosticLogLevel,
    VirtualDisplayDesc,
};
use pico_ipc::version::IpcVersion;
use pico_protocol::ch0::{
    CMD_PROCESS_SERVICE_REQUEST, Ch0Packet, SWITCH_NAME_PDC, SWITCH_NAME_PICO_CONNECT,
    build_allocate_switch_channel_request, build_allocate_switch_channel_response,
    build_connect_peer_service_request, decode_allocate_switch_channel,
};
use pico_protocol::ch1::{
    Ch1EventEnvelope, PreAuthCh1Event, decode_ch1_event, encode_ch1_mux_frame,
};
use pico_protocol::clipboard::{NormalizedClipboard, RawClipboardCandidate};
use pico_protocol::frame::{
    CHANNEL_CH0, CHANNEL_DEFAULT_PICO_CONNECT, MuxFrame, try_decode_mux_frame,
};
use pico_protocol::messages::{
    ApplyConnectPermissionRequest, ConnectPeerServiceRequest, ConnectToExternalDeviceRequest,
    ConnectionType, DeviceInfo, PicoConnectState, RESULT_CODE_INIT_CONNECT_PERMISSION, ServiceInfo,
    ServiceType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::Mutex as AsyncMutex;

/// 串行化联合 E2E 测试，确保进程级环境变量（`PICO_RS_RUNTIME_DIR`）与 `/proc/self/fd` 总计数无并发抖动。
static JOINT_LOCK: std::sync::OnceLock<AsyncMutex<()>> = std::sync::OnceLock::new();

pub(crate) fn joint_lock() -> &'static AsyncMutex<()> {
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

pub(crate) fn locate_or_build_cdylib() -> PathBuf {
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

pub(crate) fn locate_or_build_pico_gui_bin() -> PathBuf {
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

pub(crate) fn count_total_open_fds() -> usize {
    fs::read_dir("/proc/self/fd")
        .expect("无法读取 /proc/self/fd")
        .count()
}

pub(crate) fn count_fds_matching(needle: &str) -> usize {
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

pub(crate) fn is_pid_zombie(pid: u32) -> bool {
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

#[derive(Debug, Default)]
pub(crate) struct ProbeAudioBackend {
    pub(crate) virtual_mic_writes: Arc<Mutex<Vec<Vec<u8>>>>,
    pub(crate) stop_count: Arc<Mutex<u32>>,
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
pub(crate) struct ProbeClipboardBackend {
    pub(crate) written: Arc<Mutex<Vec<NormalizedClipboard>>>,
    pub(crate) next_candidates: Arc<Mutex<Vec<RawClipboardCandidate>>>,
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
pub(crate) struct ProbeVirtualDisplayTracker {
    pub(crate) created: Mutex<Vec<String>>,
    pub(crate) torndown: Mutex<Vec<String>>,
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
pub(crate) struct ProbeTrayBackend {
    pub(crate) snapshots: Arc<Mutex<Vec<TrayMenuSnapshot>>>,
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
pub(crate) struct AlwaysFailOpenXrValidator;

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

pub(crate) struct SimulatedHeadset {
    pub(crate) stream: TcpStream,
    buf: BytesMut,
}

impl SimulatedHeadset {
    pub(crate) async fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.unwrap();
        Self {
            stream,
            buf: BytesMut::with_capacity(64 * 1024),
        }
    }

    pub(crate) async fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    pub(crate) async fn send_ch0(&mut self, pkt: &Ch0Packet) {
        self.send_raw(&pkt.encode_mux_frame().unwrap()).await;
    }

    pub(crate) async fn send_ch1(&mut self, env: &Ch1EventEnvelope) {
        self.send_raw(&encode_ch1_mux_frame(CHANNEL_DEFAULT_PICO_CONNECT, env).unwrap())
            .await;
    }

    pub(crate) async fn recv_frame(&mut self) -> MuxFrame {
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

    pub(crate) async fn recv_next_ch1(&mut self) -> Ch1EventEnvelope {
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

    pub(crate) async fn complete_ch0_handshake(&mut self, service_id: &str, pdc_ch: u32) {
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

    pub(crate) async fn apply_permission_and_connect(&mut self) {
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

pub(crate) async fn connect_control_client(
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

pub(crate) async fn wait_control_response<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    expected_id: u64,
) {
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
