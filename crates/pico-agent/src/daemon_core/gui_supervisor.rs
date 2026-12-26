use std::ffi::{CString, OsStr};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::{Child, Command};

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` 为以 NUL 结尾的合法路径字符串，`libc::access` 为只读权限探测。
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

/// 按优先级解析要拉起的 `pico-gui` 可执行文件路径（对齐 `agent_launcher.rs` 探测逻辑）：
/// 1. 优先检查 `current_exe` 同目录下的 `pico-gui` 是否存在且为可执行普通文件；
/// 2. 否则按 `$PATH` 顺序查找首个可执行的 `pico-gui`；
/// 3. 均未命中时回退为 `"pico-gui"`（交由启动时系统 `PATH` 查找）。
pub fn resolve_gui_binary_with(current_exe: Option<&Path>, path_env: Option<&OsStr>) -> PathBuf {
    if let Some(sibling) = current_exe
        .and_then(Path::parent)
        .map(|d| d.join("pico-gui"))
        && is_executable_file(&sibling)
    {
        return sibling;
    }

    if let Some(path_var) = path_env {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("pico-gui");
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }

    PathBuf::from("pico-gui")
}

#[derive(Clone, Debug)]
pub struct GuiLaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl GuiLaunchSpec {
    /// 构造显式禁用按需拉起 GUI 的配置（`program` 置空，`GuiSupervisor::ensure_launched`
    /// 直接返回 `Ok(false)` 且绝不检索 `$PATH` 或派生任何子进程），供隔离测试使用。
    pub fn disabled() -> Self {
        Self {
            program: PathBuf::new(),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    /// 构造默认 `pico-gui` 定位（同目录优先、不存在时回退 `PATH`）且显式透传 `PICO_RS_RUNTIME_DIR`
    /// 的生产启动配置，确保无论 `pico-agent` 通过 `XDG_RUNTIME_DIR`、`PICO_RS_RUNTIME_DIR`
    /// 还是隔离目录启动，被拉起的 `pico-gui` 都能精确连接到同一个 `gui.sock` 与 `gui.lock`。
    pub fn for_runtime_paths(paths: &pico_ipc::runtime_dir::RuntimePaths) -> Self {
        let mut spec = Self::default();
        spec.env.push((
            pico_ipc::runtime_dir::ENV_RUNTIME_DIR.to_owned(),
            paths.base_dir().to_string_lossy().into_owned(),
        ));
        spec
    }
}

impl Default for GuiLaunchSpec {
    fn default() -> Self {
        let default_bin = resolve_gui_binary_with(
            std::env::current_exe().ok().as_deref(),
            std::env::var_os("PATH").as_deref(),
        );
        Self {
            program: default_bin,
            args: Vec::new(),
            env: Vec::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct GuiSupervisor {
    child: Option<Child>,
    launch_spec: GuiLaunchSpec,
    launch_count: u64,
    reaped_count: u64,
    last_exit_status: Option<std::process::ExitStatus>,
}

impl GuiSupervisor {
    pub fn with_launch_spec(launch_spec: GuiLaunchSpec) -> Self {
        Self {
            child: None,
            launch_spec,
            launch_count: 0,
            reaped_count: 0,
            last_exit_status: None,
        }
    }

    pub fn set_launch_spec(&mut self, launch_spec: GuiLaunchSpec) {
        self.launch_spec = launch_spec;
    }

    pub const fn launch_count(&self) -> u64 {
        self.launch_count
    }

    pub const fn reaped_count(&self) -> u64 {
        self.reaped_count
    }

    pub const fn last_exit_status(&self) -> Option<std::process::ExitStatus> {
        self.last_exit_status
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    pub fn is_running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                self.last_exit_status = Some(status);
                self.reaped_count = self.reaped_count.saturating_add(1);
                self.child = None;
                false
            }
            Err(_) => {
                self.child = None;
                false
            }
            Ok(None) => true,
        }
    }

    pub fn attach_child(&mut self, child: Child) {
        self.child = Some(child);
    }

    /// 单实例按需拉起：若已禁用或子进程仍在运行则返回 `Ok(false)` 绝不重复拉起；否则拉起并持有 `Child`。
    pub fn ensure_launched(&mut self) -> Result<bool, std::io::Error> {
        if self.launch_spec.program.as_os_str().is_empty() || self.is_running() {
            return Ok(false);
        }
        let mut cmd = Command::new(&self.launch_spec.program);
        cmd.args(&self.launch_spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in &self.launch_spec.env {
            cmd.env(k, v);
        }
        let child = cmd.spawn()?;
        self.launch_count = self.launch_count.saturating_add(1);
        self.child = Some(child);
        Ok(true)
    }

    /// 供 `DaemonCore` 的 `tokio::select!` 异步回收已退出的 `pico-gui` 子进程（确保零僵尸进程）。
    pub async fn wait_for_exit(&mut self) -> Option<std::io::Result<std::process::ExitStatus>> {
        let child = self.child.as_mut()?;
        let res = child.wait().await;
        if let Ok(status) = &res {
            self.last_exit_status = Some(*status);
            self.reaped_count = self.reaped_count.saturating_add(1);
        }
        self.child = None;
        Some(res)
    }

    /// 进程关闭时异步回收或终止并回收托管的 `pico-gui` 子进程。
    pub async fn terminate_and_reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.last_exit_status = Some(status);
                    self.reaped_count = self.reaped_count.saturating_add(1);
                }
                _ => {
                    let _ = child.kill().await;
                    if let Ok(status) = child.wait().await {
                        self.last_exit_status = Some(status);
                        self.reaped_count = self.reaped_count.saturating_add(1);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::{self as unix_fs, PermissionsExt};
    use std::path::{Path, PathBuf};

    use super::{GuiLaunchSpec, GuiSupervisor, resolve_gui_binary_with};

    #[test]
    fn disabled_launch_spec_never_spawns_or_increments_launch_count() {
        let mut supervisor = GuiSupervisor::with_launch_spec(GuiLaunchSpec::disabled());
        assert!(!supervisor.ensure_launched().unwrap());
        assert_eq!(supervisor.launch_count(), 0);
        assert_eq!(supervisor.child_pid(), None);
        assert!(!supervisor.is_running());
    }

    fn write_script(path: &Path, mode: u32) {
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn resolve_gui_binary_prefers_executable_sibling_then_path_then_bare_name() {
        let tmp = tempfile::tempdir().unwrap();
        let sibling_dir = tmp.path().join("sibling");
        let path_dir_1 = tmp.path().join("path1");
        let path_dir_2 = tmp.path().join("path2");
        let path_dir_dir_entry = tmp.path().join("path_dir_entry");
        fs::create_dir_all(&sibling_dir).unwrap();
        fs::create_dir_all(&path_dir_1).unwrap();
        fs::create_dir_all(&path_dir_2).unwrap();
        fs::create_dir_all(&path_dir_dir_entry).unwrap();

        let agent_exe = sibling_dir.join("pico-agent");
        let sibling_gui = sibling_dir.join("pico-gui");
        let path_gui_nonexec = path_dir_1.join("pico-gui");
        let path_gui_exec = path_dir_2.join("pico-gui");
        let path_gui_dir = path_dir_dir_entry.join("pico-gui");

        write_script(&agent_exe, 0o755);
        write_script(&sibling_gui, 0o755);
        write_script(&path_gui_nonexec, 0o644);
        write_script(&path_gui_exec, 0o755);
        fs::create_dir(&path_gui_dir).unwrap();

        let mut raw_path = OsString::from(":");
        raw_path
            .push(std::env::join_paths([&path_dir_dir_entry, &path_dir_1, &path_dir_2]).unwrap());

        // 1) 同目录存在可执行 pico-gui 时优先命中同目录
        assert_eq!(
            resolve_gui_binary_with(Some(&agent_exe), Some(raw_path.as_os_str())),
            sibling_gui
        );

        // 2) 同目录 pico-gui 为指向可执行文件的软链时同样命中
        let real_gui = tmp.path().join("real-pico-gui");
        write_script(&real_gui, 0o755);
        fs::remove_file(&sibling_gui).unwrap();
        unix_fs::symlink(&real_gui, &sibling_gui).unwrap();
        assert_eq!(
            resolve_gui_binary_with(Some(&agent_exe), Some(raw_path.as_os_str())),
            sibling_gui
        );

        // 3) 同目录 pico-gui 不可执行（0o644）时跳过，回退 PATH 并跳过空项/目录/无权限项命中可执行项
        fs::remove_file(&sibling_gui).unwrap();
        write_script(&sibling_gui, 0o644);
        assert_eq!(
            resolve_gui_binary_with(Some(&agent_exe), Some(raw_path.as_os_str())),
            path_gui_exec
        );

        // 4) 同目录 pico-gui 为目录或不存在时，回退 PATH 中的可执行 pico-gui
        fs::remove_file(&sibling_gui).unwrap();
        fs::create_dir(&sibling_gui).unwrap();
        assert_eq!(
            resolve_gui_binary_with(Some(&agent_exe), Some(raw_path.as_os_str())),
            path_gui_exec
        );
        fs::remove_dir(&sibling_gui).unwrap();
        assert_eq!(
            resolve_gui_binary_with(Some(&agent_exe), Some(raw_path.as_os_str())),
            path_gui_exec
        );

        // 5) current_exe 不可用时仍会探测 PATH
        assert_eq!(
            resolve_gui_binary_with(None, Some(raw_path.as_os_str())),
            path_gui_exec
        );

        // 6) 同目录与 PATH 均无可执行的 pico-gui 时，回退为裸名 "pico-gui"
        let nonexec_only_path = std::env::join_paths([&path_dir_dir_entry, &path_dir_1]).unwrap();
        assert_eq!(
            resolve_gui_binary_with(Some(&agent_exe), Some(nonexec_only_path.as_os_str())),
            PathBuf::from("pico-gui")
        );
        assert_eq!(
            resolve_gui_binary_with(Some(&agent_exe), None),
            PathBuf::from("pico-gui")
        );
        assert_eq!(
            resolve_gui_binary_with(None, None),
            PathBuf::from("pico-gui")
        );
    }
}
