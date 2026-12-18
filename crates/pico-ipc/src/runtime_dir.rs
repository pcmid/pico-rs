use std::ffi::CString;
use std::fs::{self, DirBuilder};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use crate::error::IpcError;

pub const RUNTIME_SUBDIR_NAME: &str = "pico-rs";
/// 统一覆盖三端运行时目录的环境变量（优先级高于 `XDG_RUNTIME_DIR/pico-rs`）。
pub const ENV_RUNTIME_DIR: &str = "PICO_RS_RUNTIME_DIR";
/// 可选覆盖容器直通状态目录（`$XDG_STATE_HOME/pico-rs`）的环境变量；
/// 设为空字符串 `""` 时显式禁用状态目录回退（便于无污染隔离测试）。
pub const ENV_STATE_DIR: &str = "PICO_RS_STATE_DIR";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimePaths {
    base_dir: PathBuf,
}

impl RuntimePaths {
    /// 优先解析 `PICO_RS_RUNTIME_DIR`（需为绝对路径），未设置或为空时回落至 `$XDG_RUNTIME_DIR/pico-rs`。
    pub fn from_env() -> Result<Self, IpcError> {
        Self::from_env_values(
            std::env::var_os(ENV_RUNTIME_DIR),
            std::env::var_os("XDG_RUNTIME_DIR"),
        )
    }

    fn from_env_values(
        pico_dir: Option<std::ffi::OsString>,
        xdg_dir: Option<std::ffi::OsString>,
    ) -> Result<Self, IpcError> {
        if let Some(raw) = pico_dir
            && !raw.is_empty()
        {
            let dir = PathBuf::from(raw);
            if !dir.is_absolute() {
                return Err(IpcError::InvalidXdgRuntimeDir);
            }
            return Ok(Self { base_dir: dir });
        }
        let raw_xdg = xdg_dir.ok_or(IpcError::InvalidXdgRuntimeDir)?;
        let xdg = PathBuf::from(raw_xdg);
        if !xdg.is_absolute() {
            return Err(IpcError::InvalidXdgRuntimeDir);
        }
        Ok(Self {
            base_dir: xdg.join(RUNTIME_SUBDIR_NAME),
        })
    }

    pub fn from_xdg_env() -> Result<Self, IpcError> {
        let raw = std::env::var_os("XDG_RUNTIME_DIR").ok_or(IpcError::InvalidXdgRuntimeDir)?;
        let xdg = PathBuf::from(raw);
        if !xdg.is_absolute() {
            return Err(IpcError::InvalidXdgRuntimeDir);
        }
        Ok(Self {
            base_dir: xdg.join(RUNTIME_SUBDIR_NAME),
        })
    }

    /// 解析容器直通状态目录：
    /// 1. 优先 `PICO_RS_STATE_DIR`（需为绝对路径；若显式设为空串或非法路径则返回 `None`，绝不回退宿主机 `$HOME/.local/state`）；
    /// 2. 否则按 XDG 规范解析 `$XDG_STATE_HOME/pico-rs`（仅接受绝对路径）；
    /// 3. 否则回落至 `$HOME/.local/state/pico-rs`（需 `$HOME` 为绝对路径）。
    pub fn state_from_env() -> Option<Self> {
        Self::state_from_env_values(
            std::env::var_os(ENV_STATE_DIR),
            std::env::var_os("XDG_STATE_HOME"),
            std::env::var_os("HOME"),
        )
    }

    pub fn state_from_env_values(
        pico_state_dir: Option<std::ffi::OsString>,
        xdg_state_home: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
    ) -> Option<Self> {
        if let Some(raw) = pico_state_dir {
            if raw.is_empty() {
                return None;
            }
            let dir = PathBuf::from(raw);
            return dir.is_absolute().then_some(Self { base_dir: dir });
        }
        if let Some(raw_xdg) = xdg_state_home
            && !raw_xdg.is_empty()
        {
            let xdg = PathBuf::from(raw_xdg);
            if xdg.is_absolute() {
                return Some(Self {
                    base_dir: xdg.join(RUNTIME_SUBDIR_NAME),
                });
            }
        }
        let raw_home = home?;
        if raw_home.is_empty() {
            return None;
        }
        let home_dir = PathBuf::from(raw_home);
        home_dir.is_absolute().then_some(Self {
            base_dir: home_dir
                .join(".local")
                .join("state")
                .join(RUNTIME_SUBDIR_NAME),
        })
    }

    /// 供 `pico-agent` 二进制解析容器直通状态目录：
    /// - 若显式设置了 `PICO_RS_STATE_DIR`（含空串禁用）或合法绝对路径 `XDG_STATE_HOME`，按其解析；
    /// - 否则若 `PICO_RS_RUNTIME_DIR` 显式指向了不同于默认 `$XDG_RUNTIME_DIR/pico-rs` 的隔离目录，
    ///   不隐式落入宿主机 `$HOME/.local/state/pico-rs`（返回 `None`），防止隔离实例触碰宿主状态目录；
    /// - 否则正常回落至 `$HOME/.local/state/pico-rs`。
    pub fn state_for_runtime_env() -> Option<Self> {
        Self::state_for_runtime_env_values(
            std::env::var_os(ENV_RUNTIME_DIR),
            std::env::var_os("XDG_RUNTIME_DIR"),
            std::env::var_os(ENV_STATE_DIR),
            std::env::var_os("XDG_STATE_HOME"),
            std::env::var_os("HOME"),
        )
    }

    pub fn state_for_runtime_env_values(
        pico_runtime_dir: Option<std::ffi::OsString>,
        xdg_runtime_dir: Option<std::ffi::OsString>,
        pico_state_dir: Option<std::ffi::OsString>,
        xdg_state_home: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
    ) -> Option<Self> {
        if pico_state_dir.is_some() {
            return Self::state_from_env_values(pico_state_dir, xdg_state_home, home);
        }
        if let Some(raw_xdg_state) = &xdg_state_home
            && !raw_xdg_state.is_empty()
            && Path::new(raw_xdg_state).is_absolute()
        {
            return Self::state_from_env_values(None, xdg_state_home, home);
        }
        if let Some(raw_pico_run) = &pico_runtime_dir
            && !raw_pico_run.is_empty()
        {
            let default_runtime = xdg_runtime_dir
                .as_ref()
                .filter(|raw| !raw.is_empty() && Path::new(raw).is_absolute())
                .map(|raw| PathBuf::from(raw).join(RUNTIME_SUBDIR_NAME));
            if default_runtime.as_deref() != Some(Path::new(raw_pico_run)) {
                return None;
            }
        }
        Self::state_from_env_values(None, None, home)
    }

    pub fn from_dir(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn gui_socket(&self) -> PathBuf {
        self.base_dir.join("gui.sock")
    }

    pub fn openxr_socket(&self) -> PathBuf {
        self.base_dir.join("openxr.sock")
    }

    pub fn agent_lock(&self) -> PathBuf {
        self.base_dir.join("agent.lock")
    }

    pub fn gui_lock(&self) -> PathBuf {
        self.base_dir.join("gui.lock")
    }

    pub fn openxr_state_lock(&self) -> PathBuf {
        self.base_dir.join("openxr_state.lock")
    }

    /// 确保父目录链与末级运行/状态目录均存在且通过安全校验（非软链、属主匹配当前用户、权限严格为 `0o700`）。
    pub fn ensure_secure_dir_with_parents(&self) -> Result<(), IpcError> {
        if let Some(parent) = self.base_dir.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            if let Err(err) = builder.create(parent)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(IpcError::Io(err));
            }
        }
        self.ensure_secure_dir()
    }

    pub fn ensure_secure_dir(&self) -> Result<(), IpcError> {
        if !self.base_dir.exists() {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            if let Err(err) = builder.create(&self.base_dir)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(IpcError::Io(err));
            }
        }

        let c_path = path_to_cstring(&self.base_dir)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `c_path` 以 NUL 结尾，`st` 为有效 `libc::stat` 缓冲区；使用 `lstat` 拒绝软链接目录。
        let rc = unsafe { libc::lstat(c_path.as_ptr(), &raw mut st) };
        if rc != 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }

        let file_type = st.st_mode & libc::S_IFMT;
        if file_type == libc::S_IFLNK {
            return Err(IpcError::UnsafeRuntimeDir {
                path: self.base_dir.clone(),
                reason: "runtime directory must not be a symlink",
            });
        }
        if file_type != libc::S_IFDIR {
            return Err(IpcError::UnsafeRuntimeDir {
                path: self.base_dir.clone(),
                reason: "runtime path is not a directory",
            });
        }

        // SAFETY: `geteuid` 无前置内存安全条件。
        let euid = unsafe { libc::geteuid() };
        if st.st_uid != euid {
            return Err(IpcError::UnsafeRuntimeDir {
                path: self.base_dir.clone(),
                reason: "runtime directory owner does not match effective user",
            });
        }

        if (st.st_mode & 0o777) != 0o700 {
            // SAFETY: 对已核实属主且非软链接的自身目录收紧权限为 `0o700`。
            let chmod_rc = unsafe { libc::chmod(c_path.as_ptr(), 0o700) };
            if chmod_rc != 0 {
                return Err(IpcError::Io(std::io::Error::last_os_error()));
            }
            let recheck_rc = unsafe { libc::lstat(c_path.as_ptr(), &raw mut st) };
            if recheck_rc != 0 {
                return Err(IpcError::Io(std::io::Error::last_os_error()));
            }
            if (st.st_mode & 0o777) != 0o700 {
                return Err(IpcError::UnsafeRuntimeDir {
                    path: self.base_dir.clone(),
                    reason: "failed to tighten runtime directory permissions to 0o700",
                });
            }
        }

        Ok(())
    }

    pub fn remove_stale_socket(socket_path: &Path) -> Result<(), IpcError> {
        match fs::remove_file(socket_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(IpcError::Io(err)),
        }
    }
}

#[derive(Debug)]
pub struct SingleInstanceLock {
    _fd: OwnedFd,
    path: PathBuf,
}

impl SingleInstanceLock {
    pub fn acquire(lock_path: &Path) -> Result<Self, IpcError> {
        let c_path = path_to_cstring(lock_path)?;
        let flags = libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        // SAFETY: `c_path` 为合法 C 字符串，返回的新 FD 立即移交给 `OwnedFd` 托管。
        let raw_fd = unsafe { libc::open(c_path.as_ptr(), flags, 0o600) };
        if raw_fd < 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd >= 0` 刚由 `open` 返回且归当前作用域独占。
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // SAFETY: `fd` 为有效打开句柄，使用非阻塞排他锁 `LOCK_EX | LOCK_NB`。
        let lock_rc = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if lock_rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                return Err(IpcError::AlreadyLocked {
                    path: lock_path.to_path_buf(),
                });
            }
            return Err(IpcError::Io(err));
        }

        Ok(Self {
            _fd: fd,
            path: lock_path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn path_to_cstring(path: &Path) -> Result<CString, IpcError> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        IpcError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        ))
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    #[test]
    fn from_env_values_prefers_pico_rs_runtime_dir_and_rejects_relative() {
        let p = RuntimePaths::from_env_values(
            Some(OsString::from("/tmp/custom-pico")),
            Some(OsString::from("/run/user/1000")),
        )
        .unwrap();
        assert_eq!(p.base_dir(), Path::new("/tmp/custom-pico"));

        let fallback = RuntimePaths::from_env_values(
            Some(OsString::from("")),
            Some(OsString::from("/run/user/1000")),
        )
        .unwrap();
        assert_eq!(fallback.base_dir(), Path::new("/run/user/1000/pico-rs"));

        assert!(matches!(
            RuntimePaths::from_env_values(
                Some(OsString::from("relative/pico")),
                Some(OsString::from("/run/user/1000")),
            ),
            Err(IpcError::InvalidXdgRuntimeDir)
        ));
        assert!(matches!(
            RuntimePaths::from_env_values(None, None),
            Err(IpcError::InvalidXdgRuntimeDir)
        ));
    }

    #[test]
    fn state_from_env_values_respects_override_disable_xdg_and_home_fallback() {
        let overridden = RuntimePaths::state_from_env_values(
            Some(OsString::from("/tmp/iso-state")),
            Some(OsString::from("/tmp/xdg-state")),
            Some(OsString::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(overridden.base_dir(), Path::new("/tmp/iso-state"));
        assert_eq!(
            overridden.openxr_socket(),
            Path::new("/tmp/iso-state/openxr.sock")
        );

        // 空串或相对路径 PICO_RS_STATE_DIR 显式禁用状态目录，绝不悄悄回退到宿主机 HOME
        assert_eq!(
            RuntimePaths::state_from_env_values(
                Some(OsString::from("")),
                Some(OsString::from("/tmp/xdg-state")),
                Some(OsString::from("/home/tester")),
            ),
            None
        );
        assert_eq!(
            RuntimePaths::state_from_env_values(
                Some(OsString::from("relative/state")),
                Some(OsString::from("/tmp/xdg-state")),
                Some(OsString::from("/home/tester")),
            ),
            None
        );

        // XDG_STATE_HOME 优先于 HOME/.local/state
        let from_xdg = RuntimePaths::state_from_env_values(
            None,
            Some(OsString::from("/tmp/xdg-state")),
            Some(OsString::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(from_xdg.base_dir(), Path::new("/tmp/xdg-state/pico-rs"));

        // 相对路径 XDG_STATE_HOME 按 XDG 规范忽略并回落至 HOME/.local/state/pico-rs
        let from_home = RuntimePaths::state_from_env_values(
            None,
            Some(OsString::from("relative/xdg")),
            Some(OsString::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(
            from_home.base_dir(),
            Path::new("/home/tester/.local/state/pico-rs")
        );

        assert_eq!(RuntimePaths::state_from_env_values(None, None, None), None);
    }

    #[test]
    fn state_for_runtime_env_values_blocks_implicit_home_state_for_isolated_runtime_dir() {
        // 正常生产：未设 PICO_RS_RUNTIME_DIR -> 回落至 HOME/.local/state/pico-rs
        assert_eq!(
            RuntimePaths::state_for_runtime_env_values(
                None,
                Some(OsString::from("/run/user/1000")),
                None,
                None,
                Some(OsString::from("/home/tester")),
            ),
            Some(RuntimePaths::from_dir(PathBuf::from(
                "/home/tester/.local/state/pico-rs"
            )))
        );

        // 生产 GUI 拉起：PICO_RS_RUNTIME_DIR 恰好等于默认 $XDG_RUNTIME_DIR/pico-rs -> 仍正常启用 HOME state
        assert_eq!(
            RuntimePaths::state_for_runtime_env_values(
                Some(OsString::from("/run/user/1000/pico-rs")),
                Some(OsString::from("/run/user/1000")),
                None,
                None,
                Some(OsString::from("/home/tester")),
            ),
            Some(RuntimePaths::from_dir(PathBuf::from(
                "/home/tester/.local/state/pico-rs"
            )))
        );

        // 隔离实例：PICO_RS_RUNTIME_DIR 指向非默认目录且未设 PICO_RS_STATE_DIR / XDG_STATE_HOME -> 返回 None，绝不碰宿主机 HOME
        assert_eq!(
            RuntimePaths::state_for_runtime_env_values(
                Some(OsString::from("/tmp/iso-run/pico-rs")),
                Some(OsString::from("/run/user/1000")),
                None,
                None,
                Some(OsString::from("/home/tester")),
            ),
            None
        );

        // 隔离实例同时显式设置了 XDG_STATE_HOME 或 PICO_RS_STATE_DIR -> 正常启用对应隔离 state 目录
        assert_eq!(
            RuntimePaths::state_for_runtime_env_values(
                Some(OsString::from("/tmp/iso-run/pico-rs")),
                Some(OsString::from("/run/user/1000")),
                None,
                Some(OsString::from("/tmp/iso-state")),
                Some(OsString::from("/home/tester")),
            ),
            Some(RuntimePaths::from_dir(PathBuf::from(
                "/tmp/iso-state/pico-rs"
            )))
        );
        assert_eq!(
            RuntimePaths::state_for_runtime_env_values(
                Some(OsString::from("/tmp/iso-run/pico-rs")),
                Some(OsString::from("/run/user/1000")),
                Some(OsString::from("/tmp/explicit-state")),
                None,
                Some(OsString::from("/home/tester")),
            ),
            Some(RuntimePaths::from_dir(PathBuf::from("/tmp/explicit-state")))
        );
    }

    #[test]
    fn ensure_secure_dir_with_parents_creates_0700_and_rejects_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let nested = RuntimePaths::from_dir(tmp.path().join("a/b/state/pico-rs"));
        nested.ensure_secure_dir_with_parents().unwrap();
        let mode = fs::metadata(nested.base_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);

        // 放宽权限后再次校验必须自动收紧回 0o700
        fs::set_permissions(nested.base_dir(), fs::Permissions::from_mode(0o755)).unwrap();
        nested.ensure_secure_dir_with_parents().unwrap();
        let tightened = fs::metadata(nested.base_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(tightened, 0o700);

        // 软链状态目录必须被安全拒绝
        let real_target = tmp.path().join("real-target");
        fs::create_dir_all(&real_target).unwrap();
        let sym_dir = tmp.path().join("sym-state/pico-rs");
        fs::create_dir_all(sym_dir.parent().unwrap()).unwrap();
        symlink(&real_target, &sym_dir).unwrap();
        let sym_paths = RuntimePaths::from_dir(sym_dir);
        assert!(matches!(
            sym_paths.ensure_secure_dir_with_parents(),
            Err(IpcError::UnsafeRuntimeDir { .. })
        ));
    }
}
