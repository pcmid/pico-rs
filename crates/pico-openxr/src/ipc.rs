//! 纯同步 `openxr.sock` 渲染 IPC 客户端接入与零吞错错误映射。
//!
//! 严禁在任何调用点静默吞错或伪造 `XR_SUCCESS`：服务端返回的全部 `RenderRpcError`
//! 以及传输断连/协议违规错误均显式映射为对应的 OpenXR `XrResult`。

use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::unix::io::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use openxr_sys::Result as XrResult;
use pico_ipc::IpcError;
use pico_ipc::render::{
    RenderClientError, RenderHandshakeRequest, RenderIpcClient, RenderRpcError,
};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, ENV_STATE_DIR, RUNTIME_SUBDIR_NAME, RuntimePaths};
use pico_ipc::shm::TrackingShmReader;
use pico_ipc::version::{IPC_PROTOCOL_MAJOR, IpcVersion};

/// 显式覆盖 `openxr.sock` 路径的环境变量（主要用于独立临时目录测试或自定义部署）。
pub const ENV_OPENXR_SOCKET: &str = "PICO_OPENXR_SOCKET";

/// 同步渲染 RPC 单次读写默认超时，防止对端异常挂死时永久阻塞宿主 VR 进程。
const DEFAULT_IPC_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// 解析 `openxr.sock` 有序候选路径列表：
/// 1. 若显式设置了非空 `PICO_OPENXR_SOCKET`，仅返回该路径（绝不静默回退）；
/// 2. 若显式设置了非空 `PICO_RS_RUNTIME_DIR`，以 `$PICO_RS_RUNTIME_DIR/openxr.sock` 为主路径；
///    此时仅在同步显式设置了非空 `PICO_RS_STATE_DIR` 时才追加回退路径，绝不隐式回退到宿主机默认
///    `$XDG_STATE_HOME`/`$HOME/.local/state` 穿透隔离边界；
/// 3. 否则首选 `$XDG_RUNTIME_DIR/pico-rs/openxr.sock`，并追加容器直通回退路径
///    （`PICO_RS_STATE_DIR/openxr.sock` -> `$XDG_STATE_HOME/pico-rs/openxr.sock` -> `$HOME/.local/state/pico-rs/openxr.sock`），
///    用于在隔离了 `/run/user/<uid>` 但共享 `$HOME` 的 Steam Pressure Vessel 容器内自动回退直连。
pub fn resolve_openxr_socket_candidates() -> Result<Vec<PathBuf>, XrResult> {
    resolve_openxr_socket_candidates_from_env(
        std::env::var_os(ENV_OPENXR_SOCKET),
        std::env::var_os(ENV_RUNTIME_DIR),
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::var_os(ENV_STATE_DIR),
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("HOME"),
    )
}

fn resolve_openxr_socket_candidates_from_env(
    explicit_socket: Option<OsString>,
    pico_runtime_dir: Option<OsString>,
    xdg_runtime_dir: Option<OsString>,
    pico_state_dir: Option<OsString>,
    xdg_state_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<Vec<PathBuf>, XrResult> {
    if let Some(override_path) = explicit_socket
        && !override_path.is_empty()
    {
        return Ok(vec![PathBuf::from(override_path)]);
    }

    let mut candidates = Vec::with_capacity(2);
    let explicit_runtime_dir = pico_runtime_dir.filter(|raw| !raw.is_empty());
    let has_explicit_runtime_dir = explicit_runtime_dir.is_some();

    let primary = if let Some(raw) = explicit_runtime_dir {
        let dir = PathBuf::from(raw);
        dir.is_absolute()
            .then(|| RuntimePaths::from_dir(dir).openxr_socket())
    } else if let Some(raw_xdg) = xdg_runtime_dir
        && !raw_xdg.is_empty()
    {
        let xdg = PathBuf::from(raw_xdg);
        xdg.is_absolute()
            .then(|| RuntimePaths::from_dir(xdg.join(RUNTIME_SUBDIR_NAME)).openxr_socket())
    } else {
        None
    };

    if let Some(p) = primary {
        candidates.push(p);
    }

    // 显式指定 PICO_RS_RUNTIME_DIR 时，只有显式提供了非空 PICO_RS_STATE_DIR 才允许附加回退路径，
    // 防止隔离测试/隔离实例在主路径离线时跨边界误连宿主机默认 ~/.local/state/pico-rs/openxr.sock。
    let fallback_state = if has_explicit_runtime_dir {
        pico_state_dir
            .filter(|raw| !raw.is_empty())
            .and_then(|raw| RuntimePaths::state_from_env_values(Some(raw), None, None))
    } else {
        RuntimePaths::state_from_env_values(pico_state_dir, xdg_state_home, home)
    };

    if let Some(state_paths) = fallback_state {
        let fallback = state_paths.openxr_socket();
        if !candidates.iter().any(|existing| existing == &fallback) {
            candidates.push(fallback);
        }
    }

    if candidates.is_empty() {
        return Err(XrResult::ERROR_RUNTIME_UNAVAILABLE);
    }
    Ok(candidates)
}

/// 解析首选 `openxr.sock` 路径：优先 `PICO_OPENXR_SOCKET`，否则取候选列表首项。
pub fn resolve_openxr_socket_path() -> Result<PathBuf, XrResult> {
    resolve_openxr_socket_candidates()?
        .into_iter()
        .next()
        .ok_or(XrResult::ERROR_RUNTIME_UNAVAILABLE)
}

/// 单 `XrInstance` 并发渲染 IPC 连接池上限（按需惰性建连，零后台线程）。
const MAX_POOL_CONNECTIONS: usize = 8;

struct PoolState {
    idle: Vec<RenderIpcClient>,
    live_conns: usize,
    transport_lost: bool,
}

/// 实例级零后台线程 `openxr.sock` 同步连接池：
/// - 单线程顺序调用始终复用首条主连接（零额外建连开销）；
/// - 多线程并发调用（如线程 A 阻塞于 `xrWaitSwapchainImage` 而线程 B 调用 `xrWaitFrame`/`xrEndFrame`）
///   使用主握手获发的 `client_token` 按需建立附加连接，每条 `UnixStream` 在任一时刻至多由一个调用线程独占收发，
///   既彻底解除单锁长时阻塞，又从物理上杜绝单流并发读写造成的帧交错与响应乱序。
pub struct RenderIpcPool {
    socket_paths: Vec<PathBuf>,
    app_name: String,
    client_token: Option<[u8; 16]>,
    state: Mutex<PoolState>,
    cvar: Condvar,
}

const fn lost_result(session_scoped: bool) -> XrResult {
    if session_scoped {
        XrResult::ERROR_SESSION_LOST
    } else {
        XrResult::ERROR_INSTANCE_LOST
    }
}

impl RenderIpcPool {
    fn new(
        socket_paths: Vec<PathBuf>,
        app_name: String,
        primary_client: RenderIpcClient,
        client_token: Option<[u8; 16]>,
    ) -> Self {
        Self {
            socket_paths,
            app_name,
            client_token,
            state: Mutex::new(PoolState {
                idle: vec![primary_client],
                live_conns: 1,
                transport_lost: false,
            }),
            cvar: Condvar::new(),
        }
    }

    pub fn with_client<T, F>(&self, session_scoped: bool, f: F) -> Result<T, XrResult>
    where
        F: FnOnce(&mut RenderIpcClient) -> Result<T, RenderClientError>,
    {
        let mut client = self.checkout(session_scoped)?;
        let res = f(&mut client);
        let reusable = matches!(&res, Ok(_) | Err(RenderClientError::Server(_)));
        self.checkin(if reusable { Some(client) } else { None });
        res.map_err(|err| map_render_error(&err, session_scoped))
    }

    fn checkout(&self, session_scoped: bool) -> Result<RenderIpcClient, XrResult> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.transport_lost {
                return Err(lost_result(session_scoped));
            }
            if let Some(client) = guard.idle.pop() {
                return Ok(client);
            }
            if let Some(token) = self.client_token
                && guard.live_conns < MAX_POOL_CONNECTIONS
            {
                guard.live_conns += 1;
                drop(guard);
                match self.connect_attached_client(token, session_scoped) {
                    Ok(attached) => return Ok(attached),
                    Err(err) => {
                        let mut rollback = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        let dropped_idle = rollback.idle.len();
                        rollback.idle.clear();
                        rollback.live_conns = rollback.live_conns.saturating_sub(1 + dropped_idle);
                        rollback.transport_lost = true;
                        self.cvar.notify_all();
                        return Err(err);
                    }
                }
            }
            if guard.live_conns == 0 {
                guard.transport_lost = true;
                return Err(lost_result(session_scoped));
            }
            guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn connect_attached_client(
        &self,
        token: [u8; 16],
        session_scoped: bool,
    ) -> Result<RenderIpcClient, XrResult> {
        let err_lost = || lost_result(session_scoped);
        let (_connected_path, stream) =
            connect_first_available_stream(&self.socket_paths).map_err(|_| err_lost())?;
        let mut client = RenderIpcClient::new(stream);
        let req = RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: self.app_name.clone(),
            attach_client_token: Some(token),
        };
        let (ok, _fds) = client.call(&req, &[]).map_err(|_| err_lost())?;
        if ok.negotiated_version.major != IPC_PROTOCOL_MAJOR {
            return Err(err_lost());
        }
        Ok(client)
    }

    fn checkin(&self, maybe_client: Option<RenderIpcClient>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(client) = maybe_client {
            if guard.transport_lost {
                guard.live_conns = guard.live_conns.saturating_sub(1);
                self.cvar.notify_all();
            } else {
                guard.idle.push(client);
                self.cvar.notify_one();
            }
        } else {
            let dropped_idle = guard.idle.len();
            guard.idle.clear();
            guard.live_conns = guard.live_conns.saturating_sub(1 + dropped_idle);
            guard.transport_lost = true;
            self.cvar.notify_all();
        }
    }
}

fn open_configured_stream(socket_path: &Path) -> Result<UnixStream, XrResult> {
    let stream =
        UnixStream::connect(socket_path).map_err(|_| XrResult::ERROR_RUNTIME_UNAVAILABLE)?;
    stream
        .set_read_timeout(Some(DEFAULT_IPC_IO_TIMEOUT))
        .map_err(|_| XrResult::ERROR_RUNTIME_FAILURE)?;
    stream
        .set_write_timeout(Some(DEFAULT_IPC_IO_TIMEOUT))
        .map_err(|_| XrResult::ERROR_RUNTIME_FAILURE)?;
    Ok(stream)
}

fn connect_first_available_stream(
    candidates: &[PathBuf],
) -> Result<(PathBuf, UnixStream), XrResult> {
    for candidate in candidates {
        match open_configured_stream(candidate) {
            Ok(stream) => return Ok((candidate.clone(), stream)),
            Err(XrResult::ERROR_RUNTIME_UNAVAILABLE) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(XrResult::ERROR_RUNTIME_UNAVAILABLE)
}

pub type HandshakeConnectionTuple = (RenderIpcPool, TrackingShmReader, String, Option<(u32, u32)>);

/// 连接 `openxr.sock`（主路径不可达时自动回退至 `$XDG_STATE_HOME/pico-rs/openxr.sock`）、
/// 完成 `v2.0` 握手并只读映射服务端经 `SCM_RIGHTS` 下发的 `PICOTRK2` 共享内存。
pub fn connect_and_handshake(app_name: &str) -> Result<HandshakeConnectionTuple, XrResult> {
    let candidates = resolve_openxr_socket_candidates()?;
    let (connected_path, stream) = connect_first_available_stream(&candidates)?;

    let mut client = RenderIpcClient::new(stream);
    let req = RenderHandshakeRequest {
        client_version: IpcVersion::CURRENT,
        application_name: app_name.to_owned(),
        attach_client_token: None,
    };
    let (ok, fds) = client
        .call(&req, &[])
        .map_err(|err| map_render_error(&err, false))?;

    if ok.negotiated_version.major != IPC_PROTOCOL_MAJOR {
        return Err(XrResult::ERROR_RUNTIME_UNAVAILABLE);
    }
    if fds.len() != 1 {
        let err = RenderClientError::MissingExpectedFd(
            "Handshake response must carry exactly one read-only PICOTRK2 shared memory FD",
        );
        return Err(map_render_error(&err, false));
    }

    let shm_reader = TrackingShmReader::from_readonly_fd(fds[0].as_fd())
        .map_err(|_| XrResult::ERROR_RUNTIME_FAILURE)?;
    let mut pool_paths = Vec::with_capacity(candidates.len());
    pool_paths.push(connected_path.clone());
    for candidate in candidates {
        if candidate != connected_path {
            pool_paths.push(candidate);
        }
    }
    let pool = RenderIpcPool::new(pool_paths, app_name.to_owned(), client, ok.client_token);
    let recommended_eye_extent = (ok.recommended_eye_width > 0 && ok.recommended_eye_height > 0)
        .then_some((ok.recommended_eye_width, ok.recommended_eye_height));

    // `mmap` 已建立内核引用，离开作用域后 `fds` 立即关闭原始 FD，不额外常驻占用 FD 槽位。
    Ok((pool, shm_reader, ok.runtime_name, recommended_eye_extent))
}

/// 将 `RenderRpcError` 严格映射为对应的 OpenXR 错误码，零吞错。
pub fn map_rpc_error(err: &RenderRpcError) -> XrResult {
    match err {
        RenderRpcError::VersionMismatch { .. } => XrResult::ERROR_RUNTIME_UNAVAILABLE,
        RenderRpcError::InvalidSession { .. } => XrResult::ERROR_SESSION_LOST,
        RenderRpcError::InvalidSwapchain { .. } => XrResult::ERROR_HANDLE_INVALID,
        RenderRpcError::InvalidSlotTransition { .. } => XrResult::ERROR_CALL_ORDER_INVALID,
        RenderRpcError::ProtocolViolation { .. } => XrResult::ERROR_VALIDATION_FAILURE,
        RenderRpcError::Internal { .. } => XrResult::ERROR_RUNTIME_FAILURE,
    }
}

/// 将 `RenderClientError`（包含服务端业务错误、IPC 断连、响应变体失配与缺 FD）显式映射为 `XrResult`。
pub fn map_render_error(err: &RenderClientError, session_scoped: bool) -> XrResult {
    match err {
        RenderClientError::Server(rpc_err) => map_rpc_error(rpc_err),
        RenderClientError::Transport(ipc_err) => map_ipc_error(ipc_err, session_scoped),
        RenderClientError::UnexpectedResponseVariant { .. } => XrResult::ERROR_RUNTIME_FAILURE,
        RenderClientError::MissingExpectedFd(_) => XrResult::ERROR_RUNTIME_FAILURE,
    }
}

fn map_ipc_error(err: &IpcError, session_scoped: bool) -> XrResult {
    match err {
        IpcError::UnexpectedEof => {
            if session_scoped {
                XrResult::ERROR_SESSION_LOST
            } else {
                XrResult::ERROR_INSTANCE_LOST
            }
        }
        IpcError::Io(io_err) => match io_err.kind() {
            ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected => {
                if session_scoped {
                    XrResult::ERROR_SESSION_LOST
                } else {
                    XrResult::ERROR_INSTANCE_LOST
                }
            }
            ErrorKind::ConnectionRefused | ErrorKind::NotFound => {
                XrResult::ERROR_RUNTIME_UNAVAILABLE
            }
            _ => XrResult::ERROR_RUNTIME_FAILURE,
        },
        IpcError::VersionMismatch { .. } => XrResult::ERROR_RUNTIME_UNAVAILABLE,
        IpcError::InvalidXdgRuntimeDir | IpcError::UnsafeRuntimeDir { .. } => {
            XrResult::ERROR_RUNTIME_UNAVAILABLE
        }
        IpcError::AlreadyLocked { .. }
        | IpcError::Json(_)
        | IpcError::FrameTooLarge { .. }
        | IpcError::TooManyFds { .. }
        | IpcError::AncillaryTruncated
        | IpcError::InvalidShm(_) => XrResult::ERROR_RUNTIME_FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_render_client_errors_map_to_explicit_non_success_xr_results() {
        let cases = [
            (
                RenderClientError::Server(RenderRpcError::VersionMismatch {
                    detail: "v1".to_owned(),
                }),
                false,
                XrResult::ERROR_RUNTIME_UNAVAILABLE,
            ),
            (
                RenderClientError::Server(RenderRpcError::InvalidSession { session_id: 1 }),
                true,
                XrResult::ERROR_SESSION_LOST,
            ),
            (
                RenderClientError::Server(RenderRpcError::InvalidSwapchain { swapchain_id: 2 }),
                true,
                XrResult::ERROR_HANDLE_INVALID,
            ),
            (
                RenderClientError::Server(RenderRpcError::InvalidSlotTransition {
                    detail: "bad".to_owned(),
                }),
                true,
                XrResult::ERROR_CALL_ORDER_INVALID,
            ),
            (
                RenderClientError::Server(RenderRpcError::ProtocolViolation {
                    detail: "bad".to_owned(),
                }),
                true,
                XrResult::ERROR_VALIDATION_FAILURE,
            ),
            (
                RenderClientError::Server(RenderRpcError::Internal {
                    detail: "err".to_owned(),
                }),
                true,
                XrResult::ERROR_RUNTIME_FAILURE,
            ),
            (
                RenderClientError::Transport(IpcError::UnexpectedEof),
                true,
                XrResult::ERROR_SESSION_LOST,
            ),
            (
                RenderClientError::Transport(IpcError::UnexpectedEof),
                false,
                XrResult::ERROR_INSTANCE_LOST,
            ),
            (
                RenderClientError::UnexpectedResponseVariant {
                    expected: "WaitFrame",
                    actual: "BeginFrame",
                },
                true,
                XrResult::ERROR_RUNTIME_FAILURE,
            ),
            (
                RenderClientError::MissingExpectedFd("shm"),
                false,
                XrResult::ERROR_RUNTIME_FAILURE,
            ),
        ];

        for (err, scoped, expected) in cases {
            let mapped = map_render_error(&err, scoped);
            assert_ne!(mapped, XrResult::SUCCESS);
            assert_eq!(mapped, expected);
        }
    }

    #[test]
    fn connect_attached_client_failure_marks_pool_transport_lost_and_maps_by_scope() {
        use pico_ipc::render::{RenderOkEnvelope, recv_render_request, send_render_response};
        use std::os::unix::net::UnixListener;

        for (scoped, expected_err) in [
            (true, XrResult::ERROR_SESSION_LOST),
            (false, XrResult::ERROR_INSTANCE_LOST),
        ] {
            let (c1, _s1) = UnixStream::pair().unwrap();
            let missing_path = std::env::temp_dir().join(format!(
                "pico-oxr-missing-{}-{}.sock",
                std::process::id(),
                scoped as u8
            ));
            let _ = std::fs::remove_file(&missing_path);
            let pool = RenderIpcPool::new(
                vec![missing_path],
                "unit-test".to_owned(),
                RenderIpcClient::new(c1),
                Some([0x5A; 16]),
            );

            // 模拟主连接已在另一线程借出在途（live_conns == 1，idle 为空），此时第二线程建附加连接失败
            let held_primary = pool.checkout(scoped).unwrap();
            let attach_err = pool
                .checkout(scoped)
                .err()
                .expect("missing socket must fail");
            assert_eq!(attach_err, expected_err);
            assert!(pool.state.lock().unwrap().transport_lost);

            // 即使原主连接随后归还，因池已标记 transport_lost，连接被丢弃且后续请求一致返回 LOST
            pool.checkin(Some(held_primary));
            assert_eq!(pool.state.lock().unwrap().live_conns, 0);
            assert_eq!(pool.checkout(scoped).err(), Some(expected_err));
        }

        // 服务端对附加连接返回 ProtocolViolation 时，同样统一标记 transport_lost 并按 session_scoped 映射
        let sock_path =
            std::env::temp_dir().join(format!("pico-oxr-proto-reject-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = recv_render_request(&stream).unwrap();
            let resp: Result<RenderOkEnvelope, RenderRpcError> =
                Err(RenderRpcError::ProtocolViolation {
                    detail: "expired attach token".to_owned(),
                });
            send_render_response(&stream, &resp, &[]).unwrap();
        });

        let (c2, _s2) = UnixStream::pair().unwrap();
        let pool2 = RenderIpcPool::new(
            vec![sock_path.clone()],
            "unit-test".to_owned(),
            RenderIpcClient::new(c2),
            Some([0x7B; 16]),
        );
        let held = pool2.checkout(true).unwrap();
        assert_eq!(
            pool2.checkout(true).err(),
            Some(XrResult::ERROR_SESSION_LOST)
        );
        assert!(pool2.state.lock().unwrap().transport_lost);
        pool2.checkin(Some(held));
        assert_eq!(
            pool2.checkout(false).err(),
            Some(XrResult::ERROR_INSTANCE_LOST)
        );
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn socket_candidates_fallback_order_and_pool_attached_connect_via_state_fallback() {
        use pico_ipc::render::{
            RenderHandshakeOk, RenderOkEnvelope, recv_render_request, send_render_response,
        };
        use std::os::unix::net::UnixListener;

        // 1) 显式 PICO_OPENXR_SOCKET 严格唯一，不追加回退路径
        let explicit = resolve_openxr_socket_candidates_from_env(
            Some(OsString::from("/tmp/explicit/openxr.sock")),
            Some(OsString::from("/tmp/run")),
            Some(OsString::from("/run/user/1000")),
            None,
            Some(OsString::from("/tmp/state")),
            Some(OsString::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(explicit, vec![PathBuf::from("/tmp/explicit/openxr.sock")]);

        // 2) 未设显式 socket 时按主路径 -> XDG_STATE_HOME/pico-rs/openxr.sock 排序
        let ordered = resolve_openxr_socket_candidates_from_env(
            None,
            None,
            Some(OsString::from("/run/user/1000")),
            None,
            Some(OsString::from("/tmp/iso-state")),
            Some(OsString::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(
            ordered,
            vec![
                PathBuf::from("/run/user/1000/pico-rs/openxr.sock"),
                PathBuf::from("/tmp/iso-state/pico-rs/openxr.sock"),
            ]
        );

        // 3) 容器内未设 XDG_RUNTIME_DIR 时，仍可直接返回 HOME/.local/state/pico-rs/openxr.sock
        let container_only_home = resolve_openxr_socket_candidates_from_env(
            None,
            None,
            None,
            None,
            None,
            Some(OsString::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(
            container_only_home,
            vec![PathBuf::from(
                "/home/tester/.local/state/pico-rs/openxr.sock"
            )]
        );

        // 3b) 显式指定 PICO_RS_RUNTIME_DIR 且未设 PICO_RS_STATE_DIR 时，绝不追加宿主默认 state 回退候选
        let isolated_runtime_only = resolve_openxr_socket_candidates_from_env(
            None,
            Some(OsString::from("/tmp/iso-run")),
            Some(OsString::from("/run/user/1000")),
            None,
            Some(OsString::from("/tmp/host-state")),
            Some(OsString::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(
            isolated_runtime_only,
            vec![PathBuf::from("/tmp/iso-run/openxr.sock")]
        );

        // 显式同时提供 PICO_RS_RUNTIME_DIR 与 PICO_RS_STATE_DIR 时，允许按序回退到显式 state 目录
        let isolated_both = resolve_openxr_socket_candidates_from_env(
            None,
            Some(OsString::from("/tmp/iso-run")),
            Some(OsString::from("/run/user/1000")),
            Some(OsString::from("/tmp/iso-state")),
            Some(OsString::from("/tmp/host-state")),
            Some(OsString::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(
            isolated_both,
            vec![
                PathBuf::from("/tmp/iso-run/openxr.sock"),
                PathBuf::from("/tmp/iso-state/openxr.sock"),
            ]
        );

        // 4) 主路径不可达时，RenderIpcPool 附加连接池同样自动走回退路径成功 attach
        let tmp_dir =
            std::env::temp_dir().join(format!("pico-oxr-fallback-pool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let missing_primary = tmp_dir.join("missing-run/openxr.sock");
        let fallback_sock = tmp_dir.join("state-openxr.sock");
        let listener = UnixListener::bind(&fallback_sock).unwrap();

        let expected_token = [0x42u8; 16];
        let srv = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let (req, _fds) = recv_render_request(&stream).unwrap();
            match req {
                pico_ipc::render::RenderRequestEnvelope::Handshake(hs) => {
                    assert_eq!(hs.attach_client_token, Some(expected_token));
                }
                other => panic!("expected Handshake, got {other:?}"),
            }
            let resp: Result<RenderOkEnvelope, RenderRpcError> =
                Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                    negotiated_version: IpcVersion::CURRENT,
                    runtime_name: "pico-rs".to_owned(),
                    recommended_eye_width: 1920,
                    recommended_eye_height: 1920,
                    client_token: Some(expected_token),
                }));
            send_render_response(&stream, &resp, &[]).unwrap();
        });

        let (c_primary, _s_primary) = UnixStream::pair().unwrap();
        let pool = RenderIpcPool::new(
            vec![missing_primary, fallback_sock.clone()],
            "fallback-pool-test".to_owned(),
            RenderIpcClient::new(c_primary),
            Some(expected_token),
        );
        let held_primary = pool.checkout(true).unwrap();
        let attached = pool
            .checkout(true)
            .expect("RenderIpcPool must establish attached connection via state fallback socket");
        pool.checkin(Some(attached));
        pool.checkin(Some(held_primary));
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
