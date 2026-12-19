use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// 串行化进程拉起、环境变量隔离与 `/proc` 僵尸检测用例，避免同进程内并行测试互相干扰。
pub(crate) static ENV_AND_PROC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static BUILT_AGENT_BIN: OnceLock<PathBuf> = OnceLock::new();

pub(crate) struct EnvRestoreGuard {
    prev_cfg: Option<OsString>,
    prev_state: Option<OsString>,
    prev_pico_state: Option<OsString>,
    prev_log_dir: Option<OsString>,
    prev_dbus: Option<OsString>,
    prev_steamvr: Option<OsString>,
    prev_xrizer: Option<OsString>,
}

impl EnvRestoreGuard {
    pub(crate) fn set_isolated(config_home: &Path, tmp_root: &Path) -> Self {
        let prev_cfg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_state = std::env::var_os("XDG_STATE_HOME");
        let prev_pico_state = std::env::var_os("PICO_RS_STATE_DIR");
        let prev_log_dir = std::env::var_os("PICO_RS_LOG_DIR");
        let prev_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
        let prev_steamvr = std::env::var_os("PICO_STEAMVR_OPENXR_MANIFEST");
        let prev_xrizer = std::env::var_os("PICO_XRIZER_PATH");
        let state_home = tmp_root.join("state");
        let log_dir = tmp_root.join("logs");
        // SAFETY: 受 `ENV_AND_PROC_LOCK` 互斥保护，且通过 `Drop` 保证异常路径也恢复原环境变量。
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", config_home);
            std::env::set_var("XDG_STATE_HOME", &state_home);
            std::env::remove_var("PICO_RS_STATE_DIR");
            std::env::set_var("PICO_RS_LOG_DIR", &log_dir);
            std::env::set_var("PICO_STEAMVR_OPENXR_MANIFEST", "");
            std::env::set_var("PICO_XRIZER_PATH", "");
            std::env::set_var(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/no-bus", tmp_root.display()),
            );
        }
        Self {
            prev_cfg,
            prev_state,
            prev_pico_state,
            prev_log_dir,
            prev_dbus,
            prev_steamvr,
            prev_xrizer,
        }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        // SAFETY: 受 `ENV_AND_PROC_LOCK` 互斥保护，恢复测试前原值。
        unsafe {
            match self.prev_cfg.take() {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            match self.prev_state.take() {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
            match self.prev_pico_state.take() {
                Some(v) => std::env::set_var("PICO_RS_STATE_DIR", v),
                None => std::env::remove_var("PICO_RS_STATE_DIR"),
            }
            match self.prev_log_dir.take() {
                Some(v) => std::env::set_var("PICO_RS_LOG_DIR", v),
                None => std::env::remove_var("PICO_RS_LOG_DIR"),
            }
            match self.prev_dbus.take() {
                Some(v) => std::env::set_var("DBUS_SESSION_BUS_ADDRESS", v),
                None => std::env::remove_var("DBUS_SESSION_BUS_ADDRESS"),
            }
            match self.prev_steamvr.take() {
                Some(v) => std::env::set_var("PICO_STEAMVR_OPENXR_MANIFEST", v),
                None => std::env::remove_var("PICO_STEAMVR_OPENXR_MANIFEST"),
            }
            match self.prev_xrizer.take() {
                Some(v) => std::env::set_var("PICO_XRIZER_PATH", v),
                None => std::env::remove_var("PICO_XRIZER_PATH"),
            }
        }
    }
}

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

pub(crate) fn locate_or_build_agent_binary() -> PathBuf {
    BUILT_AGENT_BIN
        .get_or_init(|| {
            let exe = std::env::current_exe().unwrap();
            let mut cmd = Command::new(env!("CARGO"));
            cmd.args([
                "build",
                "-p",
                "pico-agent",
                "--bin",
                "pico-agent",
                "--locked",
            ]);
            if std::env::var_os("CARGO_TARGET_DIR").is_none()
                && let Some(tdir) = infer_target_dir_from_exe(&exe)
            {
                cmd.arg("--target-dir").arg(tdir);
            }
            let status = cmd.status().unwrap();
            assert!(status.success(), "构建 pico-agent 失败");

            let mut out = Vec::new();
            let mut roots: Vec<PathBuf> = exe.ancestors().skip(1).map(Path::to_path_buf).collect();
            if let Some(tdir) = infer_target_dir_from_exe(&exe) {
                roots.push(tdir.join("debug"));
                roots.push(tdir.join("release"));
            }
            for root in roots {
                let p = root.join("pico-agent");
                if p.is_file() {
                    let canon = fs::canonicalize(&p).unwrap_or(p);
                    if !out.iter().any(|(_, existing)| existing == &canon) {
                        let mtime = fs::metadata(&canon)
                            .and_then(|m| m.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        out.push((mtime, canon));
                    }
                }
            }
            out.into_iter()
                .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
                .map(|(_, p)| p)
                .expect("未找到 pico-agent 二进制产物")
        })
        .clone()
}

/// 读取 Linux `/proc/<pid>/stat` 中的进程状态字符（例如 `'S'`/`'R'`/`'Z'`）；进程已退出回收则返回 `None`。
pub(crate) fn proc_state(pid: u32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1.trim_start();
    after_comm.chars().next()
}

/// 扫描 `/proc` 下是否存在以 `parent_pid` 为父进程的 `Z`（`<defunct>`）僵尸子进程。
pub(crate) fn list_zombie_children(parent_pid: u32) -> Vec<u32> {
    let mut zombies = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return zombies;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((_, tail)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = tail.split_whitespace();
        let state = fields.next();
        let ppid = fields.next().and_then(|s| s.parse::<u32>().ok());
        if state == Some("Z") && ppid == Some(parent_pid) {
            zombies.push(pid);
        }
    }
    zombies
}

pub(crate) fn is_pid_alive_non_zombie(pid: u32) -> bool {
    // SAFETY: `kill(pid, 0)` 仅探测进程存在性，不发送真实信号。
    let exists = unsafe { libc::kill(pid as libc::pid_t, 0) == 0 };
    if !exists {
        return false;
    }
    !matches!(proc_state(pid), None | Some('Z'))
}

pub(crate) async fn wait_pid_gone_and_reaped(pid: u32, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        loop {
            if proc_state(pid).is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "等待进程 {pid} 退出并完全回收超时，当前 /proc 状态={:?}",
            proc_state(pid)
        )
    });
}

pub(crate) struct DetachedPidGuard(Option<u32>);

impl DetachedPidGuard {
    pub(crate) fn new(pid: u32) -> Self {
        Self(Some(pid))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for DetachedPidGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take()
            && is_pid_alive_non_zombie(pid)
        {
            // SAFETY: 仅在测试失败清理阶段向本测试拉起的独立子进程发送 SIGTERM。
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }
}

pub(crate) fn write_exec_script(path: &Path, content: &str, mode: u32) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}
