use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use pico_ipc::IpcError;
use pico_ipc::runtime_dir::{RuntimePaths, SingleInstanceLock};

/// 正常退出状态码。
pub const EXIT_CODE_OK: u8 = 0;
/// 运行时错误退出状态码。
pub const EXIT_CODE_ERROR: u8 = 1;
/// 已有另一个 `pico-gui` 实例持有 `gui.lock` 时的安静退出状态码。
pub const EXIT_CODE_ALREADY_RUNNING: u8 = 2;

/// 可覆盖运行时目录的环境变量（与 `pico-ipc` / `pico-agent` / `pico-openxr` 统一）。
pub use pico_ipc::runtime_dir::ENV_RUNTIME_DIR as RUNTIME_DIR_ENV;

/// 仅供单次 GUI 冒烟/布局验收使用的一次性环境变量（拉起常驻 `pico-agent` 时必须剥离）。
pub const ENV_GUI_SMOKE_EXIT_MS: &str = "PICO_GUI_SMOKE_EXIT_MS";
pub const ENV_GUI_INITIAL_PAGE: &str = "PICO_GUI_INITIAL_PAGE";
pub const ENV_GUI_WINDOW_WIDTH: &str = "PICO_GUI_WINDOW_WIDTH";
pub const ENV_GUI_WINDOW_HEIGHT: &str = "PICO_GUI_WINDOW_HEIGHT";

/// 解析单次冒烟定时退出毫秒数环境变量（`PICO_GUI_SMOKE_EXIT_MS`）：
/// 先去除首尾空白再解析无符号毫秒整数；缺省、空串或非法整数均返回 `None`。
pub fn parse_smoke_exit_ms_env(raw: Option<&str>) -> Option<u64> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u64>().ok())
}

/// GUI 初始窗口尺寸默认值与安全裁剪范围（px，对标原生 Windows PICO Connect v20.6.7.8 `990×600`）。
pub const DEFAULT_WINDOW_WIDTH_PX: f32 = 990.0;
pub const DEFAULT_WINDOW_HEIGHT_PX: f32 = 600.0;
pub const MIN_WINDOW_WIDTH_PX: f32 = 990.0;
pub const MAX_WINDOW_WIDTH_PX: f32 = 3840.0;
pub const MIN_WINDOW_HEIGHT_PX: f32 = 600.0;
pub const MAX_WINDOW_HEIGHT_PX: f32 = 2160.0;

/// 解析单向窗口尺寸（宽或高）环境变量：
/// 仅接受有限且严格大于 0 的浮点数并裁剪至 `[min, max]`；
/// 缺省、空串、非数字、`NaN`、`inf`、`-inf`、`0` 或负数均安全回退为 `default`。
pub fn parse_window_dimension_env(raw: Option<&str>, min: f32, max: f32, default: f32) -> f32 {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v.clamp(min, max))
        .unwrap_or(default)
}

/// 解析初始窗口宽高 `(width, height)` 环境变量，非法值一律回退默认 `990.0 × 600.0`。
pub fn resolve_initial_window_size(
    raw_width: Option<&str>,
    raw_height: Option<&str>,
) -> (f32, f32) {
    let width = parse_window_dimension_env(
        raw_width,
        MIN_WINDOW_WIDTH_PX,
        MAX_WINDOW_WIDTH_PX,
        DEFAULT_WINDOW_WIDTH_PX,
    );
    let height = parse_window_dimension_env(
        raw_height,
        MIN_WINDOW_HEIGHT_PX,
        MAX_WINDOW_HEIGHT_PX,
        DEFAULT_WINDOW_HEIGHT_PX,
    );
    (width, height)
}

/// 解析可选的初始页面环境变量（兼容 `device`/`connection`、`settings`、`support`、`system`/`tracking`/`logs`）。
pub fn resolve_initial_page_env(raw: Option<&str>) -> Option<crate::state::NavPage> {
    raw.and_then(crate::state::NavPage::from_env_name)
}

/// 解析可选的初始页面与「系统与诊断」子视图路由（如 `tracking` -> `系统与诊断 / 追踪与链路`，`logs` -> `系统与诊断 / 诊断日志`）。
pub fn resolve_initial_route_env(
    raw: Option<&str>,
) -> Option<(
    crate::state::NavPage,
    Option<crate::state::SystemDiagSubTab>,
)> {
    raw.and_then(crate::state::resolve_initial_route)
}

/// 解析可选的初始页面、子视图与能力探测矩阵展开标记（`system_caps` / `diag_caps` 自动展开）。
pub fn resolve_initial_route_with_caps_env(
    raw: Option<&str>,
) -> Option<(
    crate::state::NavPage,
    Option<crate::state::SystemDiagSubTab>,
    bool,
)> {
    raw.and_then(crate::state::resolve_initial_route_with_caps)
}

/// 解析可选的完整初始路由（额外支持 `settings_desktop` / `settings_game` / `settings_audio` / `settings_general` / `settings_lab`）。
pub fn resolve_initial_route_full_env(raw: Option<&str>) -> Option<crate::state::InitialGuiRoute> {
    raw.and_then(crate::state::resolve_initial_route_full)
}

#[derive(Debug, thiserror::Error)]
pub enum GuiLockError {
    #[error("another control panel instance already holds the lock: {path}")]
    AlreadyRunning { path: PathBuf },

    #[error("failed to prepare runtime directory or acquire instance lock: {0}")]
    Ipc(#[from] IpcError),

    #[error("failed to create runtime parent directory: {0}")]
    Io(#[from] std::io::Error),
}

impl GuiLockError {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::AlreadyRunning { .. } => ExitCode::from(EXIT_CODE_ALREADY_RUNNING),
            Self::Ipc(_) | Self::Io(_) => ExitCode::from(EXIT_CODE_ERROR),
        }
    }
}

/// 持有 `gui.lock` 排他锁的生命周期守卫，随进程退出自动释放。
#[derive(Debug)]
pub struct GuiInstanceGuard {
    _lock: SingleInstanceLock,
    paths: RuntimePaths,
    pid: i32,
}

impl GuiInstanceGuard {
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    pub fn lock_path(&self) -> &Path {
        self._lock.path()
    }

    pub fn holder_pid(&self) -> i32 {
        self.pid
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuiLaunchConfig {
    pub runtime_dir_override: Option<PathBuf>,
}

impl GuiLaunchConfig {
    pub fn parse_from_args<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut iter = args.into_iter().skip(1);
        let mut config = Self::default();
        while let Some(arg) = iter.next() {
            let arg_ref = arg.as_ref();
            if arg_ref == "--runtime-dir" {
                let Some(value) = iter.next() else {
                    return Err("argument --runtime-dir is missing a directory path".to_owned());
                };
                config.runtime_dir_override = Some(PathBuf::from(value.as_ref()));
            } else if let Some(value) = arg_ref.strip_prefix("--runtime-dir=") {
                if value.is_empty() {
                    return Err("argument --runtime-dir cannot be empty".to_owned());
                }
                config.runtime_dir_override = Some(PathBuf::from(value));
            }
        }
        Ok(config)
    }

    pub fn resolve_runtime_paths(&self) -> Result<RuntimePaths, IpcError> {
        if let Some(dir) = &self.runtime_dir_override {
            return Ok(RuntimePaths::from_dir(dir.clone()));
        }
        RuntimePaths::from_env()
    }
}

/// 创建缺失的父目录（权限 `0o700`）、执行安全校验并抢占非阻塞排他 `gui.lock`。
pub fn acquire_gui_instance_lock(paths: &RuntimePaths) -> Result<GuiInstanceGuard, GuiLockError> {
    if let Some(parent) = paths.base_dir().parent()
        && !parent.exists()
    {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(parent)?;
    }

    paths.ensure_secure_dir()?;
    let lock_path = paths.gui_lock();

    match SingleInstanceLock::acquire(&lock_path) {
        Ok(lock) => {
            // SAFETY: `getpid` 无任何前置内存安全要求，仅用于记录当前持有锁的进程号。
            let pid = unsafe { libc::getpid() };
            tracing::debug!(pid, path = %lock_path.display(), "acquired gui.lock single-instance exclusive lock");
            Ok(GuiInstanceGuard {
                _lock: lock,
                paths: paths.clone(),
                pid,
            })
        }
        Err(IpcError::AlreadyLocked { path }) => Err(GuiLockError::AlreadyRunning { path }),
        Err(err) => Err(GuiLockError::Ipc(err)),
    }
}

/// 仅供诊断与测试检查目录权限位（`mode & 0o777`）。
pub fn runtime_dir_permissions(paths: &RuntimePaths) -> Result<u32, std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::metadata(paths.base_dir())?;
    Ok(meta.permissions().mode() & 0o777)
}
