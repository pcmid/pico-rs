use std::path::PathBuf;
use std::process::Stdio;

use tokio::process::{Child, Command};

#[derive(Clone, Debug)]
pub struct GuiLaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl GuiLaunchSpec {
    /// 构造指向同目录 `pico-gui` 且显式透传 `PICO_RS_RUNTIME_DIR` 的生产启动配置，
    /// 确保无论 `pico-agent` 通过 `XDG_RUNTIME_DIR`、`PICO_RS_RUNTIME_DIR` 还是隔离目录启动，
    /// 被拉起的 `pico-gui` 都能精确连接到同一个 `gui.sock` 与 `gui.lock`。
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
        let default_bin = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|d| d.join("pico-gui")))
            .unwrap_or_else(|| PathBuf::from("pico-gui"));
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

    /// 单实例按需拉起：若子进程仍在运行则返回 `Ok(false)` 绝不重复拉起；否则拉起并持有 `Child`。
    pub fn ensure_launched(&mut self) -> Result<bool, std::io::Error> {
        if self.is_running() {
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
