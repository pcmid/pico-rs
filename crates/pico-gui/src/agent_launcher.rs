use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use pico_ipc::control::UiLocale;
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use tokio::sync::oneshot;

use crate::ipc_client::ControlIpcHandle;
use crate::lifecycle::{
    ENV_GUI_INITIAL_PAGE, ENV_GUI_SMOKE_EXIT_MS, ENV_GUI_WINDOW_HEIGHT, ENV_GUI_WINDOW_WIDTH,
};

/// 可选覆盖 `pico-agent` 可执行文件路径的环境变量名。
///
/// 当该环境变量非空时，**仅按该指定路径定位**（不存在或不可执行时直接报错，不回退到同目录或 `$PATH`）。
pub const ENV_AGENT_BIN: &str = "PICO_RS_AGENT_BIN";

/// 默认等待新拉起的 `pico-agent` 建立 `gui.sock` 控制的超时时间。
pub const DEFAULT_AGENT_STARTUP_TIMEOUT: Duration = Duration::from_secs(8);

/// 当子进程以退出码 `0` 提前退出（可能是单实例锁竞争，由外部 `pico-agent` 抢先持锁）时，
/// 等待 `gui.sock` 建连的宽限窗口。
const ZERO_EXIT_CONNECT_GRACE: Duration = Duration::from_millis(800);

/// 当子进程异常退出（非零退出码或信号终止）时，复核外部 `pico-agent` 是否恰好已在线的短宽限窗口。
const ABNORMAL_EXIT_CONNECT_GRACE: Duration = Duration::from_millis(120);

/// 启动阶段轮询 `gui.sock` 并触发快速重连的间隔。
const STARTUP_RECONNECT_POLL_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentLaunchError {
    OverrideNotFound {
        path: PathBuf,
    },
    NotRegularFile {
        path: PathBuf,
    },
    PermissionDenied {
        path: PathBuf,
    },
    BinaryNotFound,
    SpawnFailed {
        path: PathBuf,
        kind: io::ErrorKind,
        os_code: Option<i32>,
    },
    ExitedEarly {
        code: Option<i32>,
        signal: Option<i32>,
    },
    StartupTimeout {
        timeout: Duration,
    },
}

impl AgentLaunchError {
    /// Return a localized user-facing error description for the given UI locale.
    pub fn user_message_for_locale(&self, locale: UiLocale) -> String {
        crate::i18n::agent_launch_error_message(locale, self)
    }

    /// Return a Simplified Chinese user-facing error description (default helper for legacy callers/tests).
    pub fn user_message(&self) -> String {
        self.user_message_for_locale(UiLocale::ZhCn)
    }
}

impl std::fmt::Display for AgentLaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message_for_locale(UiLocale::En))
    }
}

impl std::error::Error for AgentLaunchError {}

/// 解析要启动的 `pico-agent` 可执行文件路径：
/// 1. 若环境变量 `PICO_RS_AGENT_BIN` 非空，则**仅**校验并返回该路径（绝不静默回退）；
/// 2. 否则优先检查当前可执行文件（`std::env::current_exe()`）同目录下的 `pico-agent`；
/// 3. 仍未找到时按 `$PATH` 顺序查找可执行的 `pico-agent`。
pub fn resolve_agent_binary() -> Result<PathBuf, AgentLaunchError> {
    resolve_agent_binary_with(
        std::env::var_os(ENV_AGENT_BIN),
        std::env::current_exe().ok(),
        std::env::var_os("PATH"),
    )
}

/// 纯依赖注入版可执行文件解析函数，供单元测试确定性覆盖所有查找与异常分支。
pub fn resolve_agent_binary_with(
    override_env: Option<OsString>,
    current_exe: Option<PathBuf>,
    path_env: Option<OsString>,
) -> Result<PathBuf, AgentLaunchError> {
    if let Some(raw_override) = override_env
        && !raw_override.is_empty()
    {
        let path = PathBuf::from(raw_override);
        return validate_override_executable(&path);
    }

    let mut first_denied: Option<PathBuf> = None;

    if let Some(exe) = current_exe
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("pico-agent");
        match probe_candidate_executable(&sibling) {
            CandidateProbe::Executable => return Ok(sibling),
            CandidateProbe::PermissionDenied => {
                first_denied = Some(sibling);
            }
            CandidateProbe::NotFoundOrInvalid => {}
        }
    }

    if let Some(path_var) = path_env {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("pico-agent");
            match probe_candidate_executable(&candidate) {
                CandidateProbe::Executable => return Ok(candidate),
                CandidateProbe::PermissionDenied => {
                    if first_denied.is_none() {
                        first_denied = Some(candidate);
                    }
                }
                CandidateProbe::NotFoundOrInvalid => {}
            }
        }
    }

    if let Some(denied) = first_denied {
        return Err(AgentLaunchError::PermissionDenied { path: denied });
    }
    Err(AgentLaunchError::BinaryNotFound)
}

enum CandidateProbe {
    Executable,
    PermissionDenied,
    NotFoundOrInvalid,
}

fn validate_override_executable(path: &Path) -> Result<PathBuf, AgentLaunchError> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(AgentLaunchError::OverrideNotFound {
                path: path.to_path_buf(),
            });
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            return Err(AgentLaunchError::PermissionDenied {
                path: path.to_path_buf(),
            });
        }
        Err(_) => {
            return Err(AgentLaunchError::OverrideNotFound {
                path: path.to_path_buf(),
            });
        }
    };
    if !meta.is_file() {
        return Err(AgentLaunchError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    if !is_executable_by_current_user(path) {
        return Err(AgentLaunchError::PermissionDenied {
            path: path.to_path_buf(),
        });
    }
    Ok(path.to_path_buf())
}

fn probe_candidate_executable(path: &Path) -> CandidateProbe {
    let Ok(meta) = fs::metadata(path) else {
        return CandidateProbe::NotFoundOrInvalid;
    };
    if !meta.is_file() {
        return CandidateProbe::NotFoundOrInvalid;
    }
    if is_executable_by_current_user(path) {
        CandidateProbe::Executable
    } else {
        CandidateProbe::PermissionDenied
    }
}

fn is_executable_by_current_user(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` 为以 NUL 结尾的合法路径字符串，`libc::access` 为只读权限探测。
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

/// 已脱离进程组/控制会话启动、并由后台回收线程托管 `wait()` 的 `pico-agent` 子进程句柄。
///
/// 即使调用方直接丢弃本结构，后台回收线程仍会在子进程结束时调用 `wait()` 回收，
/// 确保 `pico-gui` 存活期间绝不产生 `<defunct>` 僵尸进程；若 `pico-gui` 先退出，
/// 由于子进程已在 `pre_exec` 中调用 `setsid()` 且标准 I/O 重定向至 `/dev/null`，
/// 子进程会交由 init/subreaper 托管继续在后台常驻运行。
pub struct SpawnedAgentProcess {
    pub pid: u32,
    pub exit_rx: oneshot::Receiver<io::Result<ExitStatus>>,
}

/// 彻底脱离当前进程生命周期拉起 `pico-agent`：
/// - 透传当前隔离环境变量（继承 `XDG_RUNTIME_DIR`、`XDG_CONFIG_HOME`、`RUST_LOG` 等，并显式写入 `PICO_RS_RUNTIME_DIR`）；
/// - 将 `stdin/stdout/stderr` 全部重定向为 `Stdio::null()`，避免关窗后触发 `SIGPIPE`；
/// - 在子进程 `pre_exec` 中调用 `libc::setsid()` 脱离控制会话与进程组；
/// - 立即交由专用后台回收线程调用 `child.wait()`，保证零僵尸进程；
/// - 严禁触碰或调用任何 `systemd` 单元。
pub fn spawn_detached_agent(
    binary_path: &Path,
    runtime_paths: &RuntimePaths,
) -> Result<SpawnedAgentProcess, AgentLaunchError> {
    let mut cmd = Command::new(binary_path);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env(ENV_RUNTIME_DIR, runtime_paths.base_dir())
        .env_remove(ENV_GUI_SMOKE_EXIT_MS)
        .env_remove(ENV_GUI_INITIAL_PAGE)
        .env_remove(ENV_GUI_WINDOW_WIDTH)
        .env_remove(ENV_GUI_WINDOW_HEIGHT);

    // SAFETY: `pre_exec` 闭包仅执行 POSIX async-signal-safe 的 `libc::setsid()`，
    // 不分配堆内存也不获取任何锁，使子进程独立于父进程组与控制终端常驻运行。
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|err| AgentLaunchError::SpawnFailed {
        path: binary_path.to_path_buf(),
        kind: err.kind(),
        os_code: err.raw_os_error(),
    })?;
    let pid = child.id();

    let (exit_tx, exit_rx) = oneshot::channel();
    if let Err(err) = std::thread::Builder::new()
        .name(format!("pico-agent-reap-{pid}"))
        .spawn(move || {
            let status = child.wait();
            let _ = exit_tx.send(status);
        })
    {
        tracing::warn!(
            pid,
            ?err,
            "failed to spawn pico-agent background reaper thread"
        );
    }

    Ok(SpawnedAgentProcess { pid, exit_rx })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchAgentOutcome {
    /// 拉起前或拉起瞬间后台已在线建连。
    AlreadyOnline,
    /// 已拉起独立后台并成功连上 `gui.sock`（携带本次拉起进程 PID）。
    Started { pid: u32 },
}

/// 完整的一键启动并等待 `gui.sock` 建连流程：
/// - 校验并解析 `pico-agent` 可执行文件；
/// - 脱离生命周期拉起子进程并托管零僵尸回收；
/// - 立即唤醒 `ControlIpcClient` 快速重连并等待进入 `Connected` 状态；
/// - 正确处理单实例锁竞争：即便本子进程因外部 `pico-agent` 抢先持锁而提前退出，只要 `gui.sock` 成功建连即按在线成功返回。
pub async fn launch_agent_and_wait(
    runtime_paths: &RuntimePaths,
    ipc: &ControlIpcHandle,
    ready_timeout: Duration,
) -> Result<LaunchAgentOutcome, AgentLaunchError> {
    if ipc.link_status().is_connected() {
        return Ok(LaunchAgentOutcome::AlreadyOnline);
    }

    let binary_path = resolve_agent_binary()?;
    launch_resolved_agent_and_wait(&binary_path, runtime_paths, ipc, ready_timeout).await
}

/// 指定已解析路径拉起并等待 `gui.sock` 建连（便于集成测试精准注入假脚本或真实二进制）。
pub async fn launch_resolved_agent_and_wait(
    binary_path: &Path,
    runtime_paths: &RuntimePaths,
    ipc: &ControlIpcHandle,
    ready_timeout: Duration,
) -> Result<LaunchAgentOutcome, AgentLaunchError> {
    if ipc.link_status().is_connected() {
        return Ok(LaunchAgentOutcome::AlreadyOnline);
    }

    let spawned = spawn_detached_agent(binary_path, runtime_paths)?;
    let pid = spawned.pid;
    let mut exit_rx = spawned.exit_rx;
    let mut exit_rx_done = false;
    let mut observed_exit: Option<(Option<i32>, Option<i32>)> = None;

    let mut link_rx = ipc.link_receiver();
    if link_rx.borrow().is_connected() {
        return Ok(LaunchAgentOutcome::Started { pid });
    }
    ipc.trigger_reconnect_now();

    let start_deadline = tokio::time::Instant::now() + ready_timeout;
    let mut effective_deadline = start_deadline;
    let mut poll_ticker = tokio::time::interval(STARTUP_RECONNECT_POLL_INTERVAL);
    poll_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if link_rx.borrow().is_connected() {
            return Ok(LaunchAgentOutcome::Started { pid });
        }

        tokio::select! {
            changed = link_rx.changed() => {
                if changed.is_err() {
                    if let Some((code, signal)) = observed_exit {
                        return Err(AgentLaunchError::ExitedEarly { code, signal });
                    }
                    return Err(AgentLaunchError::StartupTimeout { timeout: ready_timeout });
                }
                if link_rx.borrow_and_update().is_connected() {
                    return Ok(LaunchAgentOutcome::Started { pid });
                }
            }

            exit_res = &mut exit_rx, if !exit_rx_done => {
                exit_rx_done = true;
                if link_rx.borrow().is_connected() {
                    return Ok(LaunchAgentOutcome::Started { pid });
                }

                let (code, signal) = match exit_res {
                    Ok(Ok(status)) => (status.code(), status.signal()),
                    _ => (None, None),
                };
                observed_exit = Some((code, signal));
                ipc.trigger_reconnect_now();

                let grace = if code == Some(0) && signal.is_none() {
                    ZERO_EXIT_CONNECT_GRACE
                } else {
                    ABNORMAL_EXIT_CONNECT_GRACE
                };
                let grace_deadline = tokio::time::Instant::now() + grace;
                if grace_deadline < effective_deadline {
                    effective_deadline = grace_deadline;
                }
            }

            _ = poll_ticker.tick() => {
                if link_rx.borrow().is_connected() {
                    return Ok(LaunchAgentOutcome::Started { pid });
                }
                if runtime_paths.gui_socket().exists() {
                    ipc.trigger_reconnect_now();
                }
            }

            () = tokio::time::sleep_until(effective_deadline) => {
                if link_rx.borrow().is_connected() {
                    return Ok(LaunchAgentOutcome::Started { pid });
                }
                if let Some((code, signal)) = observed_exit {
                    return Err(AgentLaunchError::ExitedEarly { code, signal });
                }
                return Err(AgentLaunchError::StartupTimeout { timeout: ready_timeout });
            }
        }
    }
}
