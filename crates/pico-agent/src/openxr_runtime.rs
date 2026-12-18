use std::fs;
use std::io::Write;
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pico_ipc::control::OpenXrRuntimeActivationView;
use pico_protocol::config::OpenXrRuntimeChoice;
use serde::{Deserialize, Serialize};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 环境变量覆盖：显式指定 SteamVR 的 OpenXR 清单路径（`steamxr_linux64.json`）。
/// 设为空字符串 `""` 时禁用自动探测（便于无污染隔离测试）。
pub const ENV_STEAMVR_OPENXR_MANIFEST: &str = "PICO_STEAMVR_OPENXR_MANIFEST";
/// 环境变量覆盖：显式指定 `xrizer` 安装目录（如 `/opt/xrizer`）。
/// 设为空字符串 `""` 时禁用自动探测（便于无污染隔离测试）。
pub const ENV_XRIZER_PATH: &str = "PICO_XRIZER_PATH";
const STEAMVR_RELATIVE_MANIFEST: &str = "steamapps/common/SteamVR/steamxr_linux64.json";
const MAX_LIBRARY_FOLDERS_VDF_BYTES: u64 = 256 * 1024;
const STANDARD_XRIZER_SYSTEM_PATHS: &[&str] = &[
    "/opt/xrizer",
    "/usr/local/lib/xrizer",
    "/usr/lib/xrizer",
    "/usr/share/xrizer",
];

#[derive(Debug, thiserror::Error)]
pub enum OpenXrSwitchError {
    #[error("OpenXR runtime I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("OpenXR manifest JSON validation failed: {0}")]
    Json(#[from] serde_json::Error),

    #[error("OpenXR runtime validation failed: {0}")]
    Validation(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OpenXrRuntimeManifest {
    file_format_version: String,
    runtime: OpenXrRuntimeBody,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OpenXrRuntimeBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    library_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OpenVrPathsManifest {
    jsonid: String,
    runtime: Vec<String>,
    version: u32,
}

#[derive(Clone, Debug, Deserialize)]
struct ParsedOpenVrPathsManifest {
    version: Option<u64>,
    runtime: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OpenVrTakeoverState {
    had_original_file: bool,
    written_xrizer_dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum XrizerSource {
    /// 显式固定注入（`OpenXrRuntimeSwitcher::new` 默认 `Fixed(None)`，测试隔离绝不读取宿主机环境）。
    Fixed(Option<PathBuf>),
    /// 生产环境动态探测：按需实时调用 `detect_xrizer_dir()`，常驻后台在运行期安装/卸载/迁移 `xrizer` 无需重启。
    EnvDynamic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveRuntimeBackup {
    Absent,
    Symlink(PathBuf),
    RegularFile(Vec<u8>),
}

/// 切换前校验与测试故障注入钩子。
pub trait OpenXrSwitchValidator: Send + Sync + std::fmt::Debug {
    fn validate_after_write(
        &self,
        active_runtime_path: &Path,
        expected_library_path: &Path,
    ) -> Result<(), OpenXrSwitchError>;
}

#[derive(Debug, Default)]
pub struct DefaultOpenXrValidator {
    pub require_library_exists: bool,
}

impl OpenXrSwitchValidator for DefaultOpenXrValidator {
    fn validate_after_write(
        &self,
        active_runtime_path: &Path,
        expected_library_path: &Path,
    ) -> Result<(), OpenXrSwitchError> {
        let raw = fs::read_to_string(active_runtime_path)?;
        let manifest: OpenXrRuntimeManifest = serde_json::from_str(&raw)?;
        if manifest.file_format_version.trim().is_empty() {
            return Err(OpenXrSwitchError::Validation(
                "file_format_version must not be empty".to_owned(),
            ));
        }
        let raw_lib = Path::new(&manifest.runtime.library_path);
        let resolved_lib =
            resolve_manifest_library_path(active_runtime_path, &manifest.runtime.library_path);
        if raw_lib != expected_library_path && resolved_lib != expected_library_path {
            return Err(OpenXrSwitchError::Validation(format!(
                "manifest library_path mismatch: expected {}, got {}",
                expected_library_path.display(),
                resolved_lib.display()
            )));
        }
        if self.require_library_exists && !resolved_lib.is_file() {
            return Err(OpenXrSwitchError::Validation(format!(
                "OpenXR shared library does not exist: {}",
                resolved_lib.display()
            )));
        }
        Ok(())
    }
}

/// 负责切换 OpenXR `active_runtime.json` 与可选 OpenVR `openvrpaths.vrpath`（`xrizer` 自动接管），
/// 并在写入或校验失败时自动事务回滚原文件/软链。
///
/// 所有路径均可注入，测试中始终指向独立 `TempDir`，绝不触碰宿主机真实 `~/.config/openxr` 与 `~/.config/openvr`。
pub struct OpenXrRuntimeSwitcher {
    active_runtime_path: PathBuf,
    pico_manifest_path: PathBuf,
    pico_library_path: PathBuf,
    steamvr_manifest_path: Option<PathBuf>,
    openvr_paths_file: Option<PathBuf>,
    xrizer_source: XrizerSource,
    saved_original: Option<ActiveRuntimeBackup>,
    last_restored_original: Option<ActiveRuntimeBackup>,
    saved_openvr_original: Option<ActiveRuntimeBackup>,
    validator: Box<dyn OpenXrSwitchValidator>,
}

impl std::fmt::Debug for OpenXrRuntimeSwitcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenXrRuntimeSwitcher")
            .field("active_runtime_path", &self.active_runtime_path)
            .field("pico_manifest_path", &self.pico_manifest_path)
            .field("pico_library_path", &self.pico_library_path)
            .field("steamvr_manifest_path", &self.steamvr_manifest_path)
            .field("openvr_paths_file", &self.openvr_paths_file)
            .field("xrizer_source", &self.xrizer_source)
            .field("has_saved_original", &self.saved_original.is_some())
            .field(
                "has_saved_openvr_original",
                &self.saved_openvr_original.is_some(),
            )
            .finish()
    }
}

impl OpenXrRuntimeSwitcher {
    pub fn new(
        active_runtime_path: PathBuf,
        pico_manifest_path: PathBuf,
        pico_library_path: PathBuf,
    ) -> Self {
        Self {
            active_runtime_path,
            pico_manifest_path,
            pico_library_path,
            steamvr_manifest_path: None,
            openvr_paths_file: None,
            xrizer_source: XrizerSource::Fixed(None),
            saved_original: None,
            last_restored_original: None,
            saved_openvr_original: None,
            validator: Box::new(DefaultOpenXrValidator {
                require_library_exists: true,
            }),
        }
    }

    pub fn default_from_env() -> Self {
        let config_root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|h| h.join(".config"))
            })
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        let active_runtime_path = config_root
            .join("openxr")
            .join("1")
            .join("active_runtime.json");
        let pico_manifest_path = config_root
            .join("pico-rs")
            .join("openxr_pico_manifest.json");
        let openvr_paths_file = config_root.join("openvr").join("openvrpaths.vrpath");
        let pico_library_path = std::env::var_os("PICO_OPENXR_LIBRARY_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(|d| d.join("libopenxr_pico.so")))
                    .unwrap_or_else(|| PathBuf::from("/usr/lib/libopenxr_pico.so"))
            });

        Self::new(active_runtime_path, pico_manifest_path, pico_library_path)
            .with_steamvr_manifest(detect_steamvr_openxr_manifest())
            .with_openvr_paths_file(Some(openvr_paths_file))
            .with_dynamic_xrizer_detection()
    }

    pub fn with_steamvr_manifest(mut self, path: Option<PathBuf>) -> Self {
        self.steamvr_manifest_path = path;
        self
    }

    pub fn with_openvr_paths_file(mut self, path: Option<PathBuf>) -> Self {
        self.openvr_paths_file = path;
        self
    }

    pub fn with_xrizer_dir(mut self, path: Option<PathBuf>) -> Self {
        self.xrizer_source = XrizerSource::Fixed(path);
        self
    }

    pub fn with_dynamic_xrizer_detection(mut self) -> Self {
        self.xrizer_source = XrizerSource::EnvDynamic;
        self
    }

    pub fn with_validator(mut self, validator: Box<dyn OpenXrSwitchValidator>) -> Self {
        self.validator = validator;
        self
    }

    pub fn active_runtime_path(&self) -> &Path {
        &self.active_runtime_path
    }

    pub fn pico_manifest_path(&self) -> &Path {
        &self.pico_manifest_path
    }

    pub fn pico_library_path(&self) -> &Path {
        &self.pico_library_path
    }

    pub fn openvr_paths_file(&self) -> Option<&Path> {
        self.openvr_paths_file.as_deref()
    }

    pub fn xrizer_dir(&self) -> Option<PathBuf> {
        match &self.xrizer_source {
            XrizerSource::Fixed(opt) => opt.clone(),
            XrizerSource::EnvDynamic => detect_xrizer_dir(),
        }
    }

    fn resolve_valid_xrizer_dir(&self) -> Option<PathBuf> {
        match &self.xrizer_source {
            XrizerSource::Fixed(opt) => {
                opt.as_ref().filter(|dir| is_valid_xrizer_dir(dir)).cloned()
            }
            XrizerSource::EnvDynamic => detect_xrizer_dir(),
        }
    }

    fn takeover_state_path(&self) -> PathBuf {
        openvr_takeover_state_path(&self.pico_manifest_path)
    }

    /// 切换 OpenXR 运行时（并在已配置 `openvrpaths.vrpath` 且探测到 `xrizer` 时同步切换/还原 OpenVR 路径）。
    /// 任何写盘、软链替换或写后校验失败都会自动完整回滚至切换前状态，
    /// 且仅在本次切换成功后才写入首次原始备份，避免失败调用污染回滚槽。
    pub fn switch_to(&mut self, choice: OpenXrRuntimeChoice) -> Result<(), OpenXrSwitchError> {
        let pre_switch_backup = capture_backup(&self.active_runtime_path)?;
        let pre_openvr_snapshot = if let Some(vrpath) = &self.openvr_paths_file {
            let backup_file = openvr_backup_path(vrpath);
            let state_file = self.takeover_state_path();
            Some((
                vrpath.clone(),
                capture_backup(vrpath)?,
                backup_file.clone(),
                capture_backup(&backup_file)?,
                state_file.clone(),
                capture_backup(&state_file)?,
            ))
        } else {
            None
        };

        let res = match choice {
            OpenXrRuntimeChoice::OpenXr => self.apply_pico_openxr(),
            OpenXrRuntimeChoice::SteamXr => self.apply_steamxr(),
        };

        if let Err(err) = res {
            // 自动回滚到切换前快照（恢复原文件字节、原软链目标，或删除新建文件）
            if let Err(rb_err) = restore_backup(&self.active_runtime_path, &pre_switch_backup) {
                tracing::error!(
                    ?rb_err,
                    path = %self.active_runtime_path.display(),
                    "OpenXR active_runtime.json rollback failed"
                );
            }
            if let Some((vrpath, pre_vr, backup_file, pre_bp, state_file, pre_state)) =
                &pre_openvr_snapshot
            {
                if let Err(rb_err) = restore_backup(vrpath, pre_vr) {
                    tracing::error!(
                        ?rb_err,
                        path = %vrpath.display(),
                        "OpenVR openvrpaths.vrpath rollback failed"
                    );
                }
                if let Err(rb_err) = restore_backup(backup_file, pre_bp) {
                    tracing::error!(
                        ?rb_err,
                        path = %backup_file.display(),
                        "OpenVR openvrpaths.vrpath backup file rollback failed"
                    );
                }
                if let Err(rb_err) = restore_backup(state_file, pre_state) {
                    tracing::error!(
                        ?rb_err,
                        path = %state_file.display(),
                        "OpenVR takeover metadata rollback failed"
                    );
                }
            }
            return Err(err);
        }

        match choice {
            OpenXrRuntimeChoice::OpenXr => {
                if Self::is_non_pico_backup(
                    &pre_switch_backup,
                    &self.pico_manifest_path,
                    &self.pico_library_path,
                ) {
                    if !self.saved_original.as_ref().is_some_and(|b| {
                        Self::is_non_pico_backup(
                            b,
                            &self.pico_manifest_path,
                            &self.pico_library_path,
                        )
                    }) {
                        self.saved_original = Some(pre_switch_backup);
                    }
                } else if let Some(prev) = self.last_restored_original.take() {
                    self.saved_original = Some(prev);
                } else if self.saved_original.is_none() {
                    self.saved_original = Some(pre_switch_backup);
                }
                self.last_restored_original = None;

                if let Some(xdir) = self.resolve_valid_xrizer_dir()
                    && let Some((_, pre_vr, _, pre_bp, _, pre_state)) = pre_openvr_snapshot
                    && self.saved_openvr_original.is_none()
                    && matches!(pre_bp, ActiveRuntimeBackup::Absent)
                    && matches!(pre_state, ActiveRuntimeBackup::Absent)
                    && !Self::is_openvr_backup_pointing_to_dir(&pre_vr, &xdir)
                {
                    self.saved_openvr_original = Some(pre_vr);
                }
            }
            OpenXrRuntimeChoice::SteamXr => {
                if let Some(backup) = self.saved_original.take()
                    && Self::is_non_pico_backup(
                        &backup,
                        &self.pico_manifest_path,
                        &self.pico_library_path,
                    )
                {
                    self.last_restored_original = Some(backup);
                }
                self.saved_openvr_original = None;
            }
        }

        Ok(())
    }

    /// 供 `ControlCommand::SetSystemOpenXrRuntime { activate_pico }` 调用的系统 OpenXR 激活/切回入口，
    /// 与 `switch_to` 共用单一真值切换与备份恢复语义。
    pub fn set_system_openxr_runtime(
        &mut self,
        activate_pico: bool,
    ) -> Result<(), OpenXrSwitchError> {
        self.switch_to(if activate_pico {
            OpenXrRuntimeChoice::OpenXr
        } else {
            OpenXrRuntimeChoice::SteamXr
        })
    }

    /// 检查当前磁盘上的 `active_runtime.json` 是否真实有效指向本机的 `pico_library_path`
    /// （若为悬空软链、目标清单缺失、JSON 损坏或共享库缺失均返回 `false`）。
    pub fn is_pico_currently_active(&self) -> bool {
        let Ok(raw) = fs::read_to_string(&self.active_runtime_path) else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<OpenXrRuntimeManifest>(&raw) else {
            return false;
        };
        if parsed.file_format_version.trim().is_empty() {
            return false;
        }
        let raw_lib = Path::new(&parsed.runtime.library_path);
        let resolved_lib =
            resolve_manifest_library_path(&self.active_runtime_path, &parsed.runtime.library_path);
        (raw_lib == self.pico_library_path || resolved_lib == self.pico_library_path)
            && resolved_lib.is_file()
    }

    /// 检查当前磁盘上的 `active_runtime.json` 是否真实有效指向已探测到的 SteamVR 清单
    /// （或本次会话已备份/回滚的非 PICO 原始配置）。
    pub fn is_steamvr_currently_active(&self) -> bool {
        if self.is_pico_currently_active() {
            return false;
        }
        if let Some(steam_manifest) = &self.steamvr_manifest_path
            && is_valid_steamvr_manifest_file(steam_manifest)
            && let Ok(active_raw) = fs::read_to_string(&self.active_runtime_path)
            && let Ok(active_parsed) = serde_json::from_str::<OpenXrRuntimeManifest>(&active_raw)
            && !active_parsed.file_format_version.trim().is_empty()
            && let Ok(steam_raw) = fs::read_to_string(steam_manifest)
            && let Ok(steam_parsed) = serde_json::from_str::<OpenXrRuntimeManifest>(&steam_raw)
        {
            let active_real = resolve_real_manifest_path(&self.active_runtime_path);
            let steam_real = resolve_real_manifest_path(steam_manifest);
            let active_lib = resolve_manifest_library_path(
                &self.active_runtime_path,
                &active_parsed.runtime.library_path,
            );
            let steam_lib =
                resolve_manifest_library_path(steam_manifest, &steam_parsed.runtime.library_path);
            if (active_real == steam_real || active_lib == steam_lib) && active_lib.is_file() {
                return true;
            }
        }
        if let Some(backup) = self
            .saved_original
            .as_ref()
            .or(self.last_restored_original.as_ref())
            && Self::is_non_pico_backup(backup, &self.pico_manifest_path, &self.pico_library_path)
        {
            return self.active_runtime_matches_backup(backup);
        }
        false
    }

    fn is_non_pico_backup(
        backup: &ActiveRuntimeBackup,
        pico_manifest_path: &Path,
        pico_library_path: &Path,
    ) -> bool {
        match backup {
            ActiveRuntimeBackup::Absent => false,
            ActiveRuntimeBackup::Symlink(target) => target != pico_manifest_path,
            ActiveRuntimeBackup::RegularFile(bytes) => {
                if let Ok(parsed) = serde_json::from_slice::<OpenXrRuntimeManifest>(bytes) {
                    Path::new(&parsed.runtime.library_path) != pico_library_path
                } else {
                    true
                }
            }
        }
    }

    fn active_runtime_matches_backup(&self, backup: &ActiveRuntimeBackup) -> bool {
        match backup {
            ActiveRuntimeBackup::Absent => false,
            ActiveRuntimeBackup::Symlink(expected_target) => {
                fs::read_link(&self.active_runtime_path).ok().as_ref() == Some(expected_target)
                    && fs::metadata(&self.active_runtime_path).is_ok()
            }
            ActiveRuntimeBackup::RegularFile(expected_bytes) => {
                fs::symlink_metadata(&self.active_runtime_path)
                    .ok()
                    .is_some_and(|m| !m.file_type().is_symlink())
                    && fs::read(&self.active_runtime_path).ok().as_ref() == Some(expected_bytes)
            }
        }
    }

    fn has_restorable_original(&self) -> bool {
        self.saved_original
            .as_ref()
            .or(self.last_restored_original.as_ref())
            .is_some_and(|backup| {
                Self::is_non_pico_backup(backup, &self.pico_manifest_path, &self.pico_library_path)
            })
    }

    pub fn can_rollback(&self) -> bool {
        self.has_restorable_original()
            || self
                .steamvr_manifest_path
                .as_ref()
                .is_some_and(|p| is_valid_steamvr_manifest_file(p))
    }

    /// 检查当前磁盘上的 `openvrpaths.vrpath` 是否有效指向探测到的 `xrizer` 目录。
    pub fn is_xrizer_currently_active(&self) -> bool {
        let Some(xdir) = self.resolve_valid_xrizer_dir() else {
            return false;
        };
        let Some(vrpath) = &self.openvr_paths_file else {
            return false;
        };
        is_openvr_pointing_to_dir(vrpath, &xdir)
    }

    /// 检查磁盘是否存在尚未还原的 `pico-rs` OpenVR 接管备份或残留（即便 `xrizer` 现已卸载或迁移）。
    pub fn has_pending_openvr_restore(&self) -> bool {
        self.has_pending_openvr_restore_with_active(self.is_xrizer_currently_active())
    }

    fn has_pending_openvr_restore_with_active(&self, is_xrizer_active: bool) -> bool {
        let Some(vrpath) = &self.openvr_paths_file else {
            return false;
        };
        if is_xrizer_active || fs::symlink_metadata(openvr_backup_path(vrpath)).is_ok() {
            return true;
        }
        read_openvr_takeover_state(&self.takeover_state_path()).is_some_and(|state| {
            is_openvr_pointing_to_dir(vrpath, Path::new(&state.written_xrizer_dir))
        })
    }

    /// 读取当前磁盘 `openvrpaths.vrpath` 的首个 `runtime` 路径（文件缺失或非法时返回 `None`）。
    pub fn active_openvr_runtime_path(&self) -> Option<String> {
        let vrpath = self.openvr_paths_file.as_deref()?;
        read_active_openvr_runtime_path(vrpath).map(|p| p.to_string_lossy().into_owned())
    }

    fn is_openvr_backup_pointing_to_dir(backup: &ActiveRuntimeBackup, target_dir: &Path) -> bool {
        match backup {
            ActiveRuntimeBackup::Absent => false,
            ActiveRuntimeBackup::RegularFile(bytes) => parse_openvr_runtime_first_path(bytes)
                .is_some_and(|p| paths_refer_to_same_location(&p, target_dir)),
            ActiveRuntimeBackup::Symlink(target) => is_openvr_pointing_to_dir(target, target_dir),
        }
    }

    /// 构造供 `DaemonStateView.openxr_runtime` 上报的运行时激活状态快照。
    pub fn activation_view(
        &self,
        last_error: Option<String>,
        preferred_runtime: Option<OpenXrRuntimeChoice>,
    ) -> OpenXrRuntimeActivationView {
        let active_manifest_path = match fs::symlink_metadata(&self.active_runtime_path) {
            Ok(meta) if meta.file_type().is_symlink() => fs::read_link(&self.active_runtime_path)
                .ok()
                .filter(|_| fs::metadata(&self.active_runtime_path).is_ok())
                .map(|p| p.to_string_lossy().into_owned()),
            Ok(_) => Some(self.active_runtime_path.to_string_lossy().into_owned()),
            Err(_) => None,
        };
        let detected_xrizer = self.resolve_valid_xrizer_dir();
        let is_xrizer_active = detected_xrizer
            .as_deref()
            .zip(self.openvr_paths_file.as_deref())
            .is_some_and(|(xdir, vrpath)| is_openvr_pointing_to_dir(vrpath, xdir));
        let has_pending_openvr_restore =
            self.has_pending_openvr_restore_with_active(is_xrizer_active);
        OpenXrRuntimeActivationView {
            is_pico_active: self.is_pico_currently_active(),
            is_steamvr_active: self.is_steamvr_currently_active(),
            preferred_runtime,
            active_manifest_path,
            can_rollback: self.can_rollback(),
            last_error,
            xrizer_detected_path: detected_xrizer.map(|dir| dir.to_string_lossy().into_owned()),
            is_xrizer_active,
            openvr_active_runtime_path: self.active_openvr_runtime_path(),
            has_pending_openvr_restore,
        }
    }

    fn apply_pico_openxr(&self) -> Result<(), OpenXrSwitchError> {
        let manifest = OpenXrRuntimeManifest {
            file_format_version: "1.0.0".to_owned(),
            runtime: OpenXrRuntimeBody {
                name: Some("pico-rs".to_owned()),
                library_path: self.pico_library_path.to_string_lossy().into_owned(),
            },
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;

        if let Some(parent) = self.pico_manifest_path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write_file(&self.pico_manifest_path, &manifest_bytes)?;

        if let Some(parent) = self.active_runtime_path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_replace_symlink(&self.active_runtime_path, &self.pico_manifest_path)?;

        self.validator
            .validate_after_write(&self.active_runtime_path, &self.pico_library_path)?;

        if let Some(vrpath) = &self.openvr_paths_file
            && let Some(xdir) = self.resolve_valid_xrizer_dir()
        {
            self.apply_xrizer_openvr_paths(vrpath, &xdir)?;
        }

        Ok(())
    }

    fn apply_xrizer_openvr_paths(
        &self,
        vrpath: &Path,
        xrizer_dir: &Path,
    ) -> Result<(), OpenXrSwitchError> {
        let backup_path = openvr_backup_path(vrpath);
        let state_path = self.takeover_state_path();
        let existing_state = read_openvr_takeover_state(&state_path);
        let backup_exists = fs::symlink_metadata(&backup_path).is_ok();
        let vrpath_exists = fs::symlink_metadata(vrpath).is_ok();
        let already_pointing_previous_takeover = existing_state
            .as_ref()
            .is_some_and(|st| is_openvr_pointing_to_dir(vrpath, Path::new(&st.written_xrizer_dir)));
        let already_pointing_target = is_openvr_pointing_to_dir(vrpath, xrizer_dir);

        let should_backup_current = !backup_exists
            && vrpath_exists
            && !already_pointing_target
            && !already_pointing_previous_takeover;
        let had_original_file = if should_backup_current {
            let original = capture_backup(vrpath)?;
            restore_backup(&backup_path, &original)?;
            true
        } else if backup_exists {
            true
        } else {
            existing_state
                .as_ref()
                .is_some_and(|prev_state| prev_state.had_original_file)
        };

        let next_state = OpenVrTakeoverState {
            had_original_file,
            written_xrizer_dir: xrizer_dir.to_string_lossy().into_owned(),
        };
        if let Some(parent) = state_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let state_bytes = serde_json::to_vec_pretty(&next_state)?;
        atomic_write_file(&state_path, &state_bytes)?;

        let manifest = OpenVrPathsManifest {
            jsonid: "vrpathreg".to_owned(),
            runtime: vec![xrizer_dir.to_string_lossy().into_owned()],
            version: 1,
        };
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        if let Some(parent) = vrpath.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write_file(vrpath, &bytes)?;

        if !is_openvr_pointing_to_dir(vrpath, xrizer_dir) || !is_valid_xrizer_dir(xrizer_dir) {
            return Err(OpenXrSwitchError::Validation(format!(
                "OpenVR openvrpaths.vrpath validation failed for xrizer directory: {}",
                xrizer_dir.display()
            )));
        }
        Ok(())
    }

    fn restore_openvr_paths_on_deactivate(&self, vrpath: &Path) -> Result<(), OpenXrSwitchError> {
        let backup_path = openvr_backup_path(vrpath);
        let state_path = self.takeover_state_path();
        let existing_state = read_openvr_takeover_state(&state_path);

        if fs::symlink_metadata(&backup_path).is_ok() {
            let disk_backup = capture_backup(&backup_path)?;
            restore_backup(vrpath, &disk_backup)?;
            remove_file_if_exists(&backup_path)?;
            remove_file_if_exists(&state_path)?;
            return Ok(());
        }

        let pointing_to_taken_over_xrizer = existing_state
            .as_ref()
            .is_some_and(|st| is_openvr_pointing_to_dir(vrpath, Path::new(&st.written_xrizer_dir)))
            || self
                .xrizer_dir()
                .as_deref()
                .is_some_and(|xdir| is_openvr_pointing_to_dir(vrpath, xdir));

        if pointing_to_taken_over_xrizer {
            if let Some(orig) = &self.saved_openvr_original {
                restore_backup(vrpath, orig)?;
            } else {
                remove_file_if_exists(vrpath)?;
            }
        }
        remove_file_if_exists(&state_path)?;
        Ok(())
    }

    fn apply_steamxr(&self) -> Result<(), OpenXrSwitchError> {
        let mut active_restored = false;
        if let Some(steam_manifest) = &self.steamvr_manifest_path {
            if is_valid_steamvr_manifest_file(steam_manifest) {
                let raw = fs::read_to_string(steam_manifest)?;
                let parsed: OpenXrRuntimeManifest = serde_json::from_str(&raw)?;
                let expected_lib =
                    resolve_manifest_library_path(steam_manifest, &parsed.runtime.library_path);
                if let Some(parent) = self.active_runtime_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                atomic_replace_symlink(&self.active_runtime_path, steam_manifest)?;
                self.validator
                    .validate_after_write(&self.active_runtime_path, &expected_lib)?;
                active_restored = true;
            } else if !self.has_restorable_original() {
                return Err(OpenXrSwitchError::Validation(format!(
                    "SteamVR OpenXR manifest does not exist or is invalid: {}",
                    steam_manifest.display()
                )));
            }
        }

        if !active_restored
            && self.has_restorable_original()
            && let Some(backup) = self
                .saved_original
                .as_ref()
                .or(self.last_restored_original.as_ref())
        {
            restore_backup(&self.active_runtime_path, backup)?;
            active_restored = true;
        }

        if !active_restored {
            if let Some(original) = &self.saved_original {
                return match original {
                    ActiveRuntimeBackup::Absent => Err(OpenXrSwitchError::Validation(
                        "SteamVR OpenXR runtime not detected and no previous active_runtime.json available to restore"
                            .to_owned(),
                    )),
                    _ => Err(OpenXrSwitchError::Validation(
                        "SteamVR OpenXR runtime not detected".to_owned(),
                    )),
                };
            }

            return Err(OpenXrSwitchError::Validation(
                "SteamVR OpenXR manifest path is not configured".to_owned(),
            ));
        }

        if let Some(vrpath) = &self.openvr_paths_file {
            self.restore_openvr_paths_on_deactivate(vrpath)?;
        }

        Ok(())
    }
}

pub fn capture_backup(path: &Path) -> Result<ActiveRuntimeBackup, OpenXrSwitchError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let target = fs::read_link(path)?;
                Ok(ActiveRuntimeBackup::Symlink(target))
            } else {
                let bytes = fs::read(path)?;
                Ok(ActiveRuntimeBackup::RegularFile(bytes))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ActiveRuntimeBackup::Absent),
        Err(err) => Err(OpenXrSwitchError::Io(err)),
    }
}

pub fn restore_backup(path: &Path, backup: &ActiveRuntimeBackup) -> Result<(), OpenXrSwitchError> {
    match backup {
        ActiveRuntimeBackup::Absent => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(OpenXrSwitchError::Io(err)),
        },
        ActiveRuntimeBackup::Symlink(target) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            atomic_replace_symlink(path, target)
        }
        ActiveRuntimeBackup::RegularFile(bytes) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            atomic_write_file(path, bytes)
        }
    }
}

fn atomic_write_file(path: &Path, contents: &[u8]) -> Result<(), OpenXrSwitchError> {
    let parent = path.parent().ok_or_else(|| {
        OpenXrSwitchError::Validation("target path has no parent directory".to_owned())
    })?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("active_runtime.json"),
        std::process::id(),
        seq
    );
    let tmp_path = parent.join(tmp_name);

    let write_result = (|| -> Result<(), OpenXrSwitchError> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

fn atomic_replace_symlink(link_path: &Path, target: &Path) -> Result<(), OpenXrSwitchError> {
    let parent = link_path.parent().ok_or_else(|| {
        OpenXrSwitchError::Validation("symlink target path has no parent directory".to_owned())
    })?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.symlink.{}.{}",
        link_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("active_runtime.json"),
        std::process::id(),
        seq
    );
    let tmp_link = parent.join(tmp_name);

    let res = (|| -> Result<(), OpenXrSwitchError> {
        unix_fs::symlink(target, &tmp_link)?;
        fs::rename(&tmp_link, link_path)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp_link);
    }
    res
}

fn resolve_real_manifest_path(manifest_path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(manifest_path) {
        return canon;
    }
    if let Ok(target) = fs::read_link(manifest_path) {
        if target.is_absolute() {
            return target;
        }
        if let Some(parent) = manifest_path.parent() {
            return parent.join(target);
        }
    }
    manifest_path.to_path_buf()
}

fn resolve_manifest_library_path(manifest_path: &Path, raw_library_path: &str) -> PathBuf {
    let lib = Path::new(raw_library_path);
    if lib.is_absolute() {
        return lib.to_path_buf();
    }
    let real_manifest = resolve_real_manifest_path(manifest_path);
    match real_manifest.parent() {
        Some(parent) => parent.join(lib),
        None => lib.to_path_buf(),
    }
}

pub fn is_valid_steamvr_manifest_file(manifest_path: &Path) -> bool {
    if !manifest_path.is_file() {
        return false;
    }
    let Ok(raw) = fs::read_to_string(manifest_path) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<OpenXrRuntimeManifest>(&raw) else {
        return false;
    };
    if parsed.file_format_version.trim().is_empty() || parsed.runtime.library_path.trim().is_empty()
    {
        return false;
    }
    resolve_manifest_library_path(manifest_path, &parsed.runtime.library_path).is_file()
}

fn extract_vdf_library_paths(vdf_text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in vdf_text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("\"path\"") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(after_quote) = rest.strip_prefix('"') else {
            continue;
        };
        let mut unescaped = String::new();
        let mut chars = after_quote.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next_ch) = chars.next() {
                    unescaped.push(next_ch);
                }
            } else if ch == '"' {
                closed = true;
                break;
            } else {
                unescaped.push(ch);
            }
        }
        if closed && !unescaped.is_empty() {
            paths.push(PathBuf::from(unescaped));
        }
    }
    paths
}

pub fn detect_steamvr_openxr_manifest_from_roots(steam_roots: &[PathBuf]) -> Option<PathBuf> {
    let mut visited = Vec::new();
    for root in steam_roots {
        if visited.contains(root) {
            continue;
        }
        visited.push(root.clone());

        let direct = root.join(STEAMVR_RELATIVE_MANIFEST);
        if is_valid_steamvr_manifest_file(&direct) {
            return Some(direct);
        }

        let vdf_path = root.join("steamapps/libraryfolders.vdf");
        if let Ok(meta) = fs::metadata(&vdf_path)
            && meta.is_file()
            && meta.len() <= MAX_LIBRARY_FOLDERS_VDF_BYTES
            && let Ok(vdf_raw) = fs::read_to_string(&vdf_path)
        {
            for lib_root in extract_vdf_library_paths(&vdf_raw) {
                let candidate = lib_root.join(STEAMVR_RELATIVE_MANIFEST);
                if is_valid_steamvr_manifest_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn detect_steamvr_openxr_manifest() -> Option<PathBuf> {
    if let Some(override_val) = std::env::var_os(ENV_STEAMVR_OPENXR_MANIFEST) {
        if override_val.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(override_val);
        return is_valid_steamvr_manifest_file(&candidate).then_some(candidate);
    }

    let mut roots = Vec::new();
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        roots.push(xdg_data.join("Steam"));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        roots.push(home.join(".local/share/Steam"));
        roots.push(home.join(".steam/steam"));
        roots.push(home.join(".steam/root"));
        roots.push(home.join(".var/app/com.valvesoftware.Steam/data/Steam"));
    }
    detect_steamvr_openxr_manifest_from_roots(&roots)
}

/// 返回与指定 `openvrpaths.vrpath` 同目录的持久化备份路径（`<path>.pico-rs-backup`）。
pub fn openvr_backup_path(openvr_paths_file: &Path) -> PathBuf {
    let mut name = openvr_paths_file.as_os_str().to_os_string();
    name.push(".pico-rs-backup");
    PathBuf::from(name)
}

/// 返回与 `openxr_pico_manifest.json` 同目录的 OpenVR 接管状态元数据路径（`openvr_takeover_state.json`）。
pub fn openvr_takeover_state_path(pico_manifest_path: &Path) -> PathBuf {
    match pico_manifest_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("openvr_takeover_state.json"),
        _ => PathBuf::from("openvr_takeover_state.json"),
    }
}

fn read_openvr_takeover_state(path: &Path) -> Option<OpenVrTakeoverState> {
    let raw = fs::read(path).ok()?;
    let parsed: OpenVrTakeoverState = serde_json::from_slice(&raw).ok()?;
    if parsed.written_xrizer_dir.trim().is_empty() {
        return None;
    }
    Some(parsed)
}

/// 校验目录是否为有效的 `xrizer` OpenVR 兼容层目录（要求存在 `vrclient.so`）。
pub fn is_valid_xrizer_dir(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        dir.join("bin/linux64/vrclient.so").is_file() || dir.join("bin/vrclient.so").is_file()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        dir.join("bin/vrclient.so").is_file() || dir.join("bin/linux64/vrclient.so").is_file()
    }
}

pub fn detect_xrizer_dir_from_candidates(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|dir| is_valid_xrizer_dir(dir))
        .cloned()
}

/// 探测本机 `xrizer` 安装目录：
/// - 若环境变量 `PICO_XRIZER_PATH` 已设置：空串禁用探测返回 `None`；非空则仅校验该路径（不回退扫系统目录）；
/// - 否则按标准安装路径顺序探测（`/opt/xrizer` 等及 `$XDG_DATA_HOME/xrizer` / `$HOME/.local/share/xrizer`）。
pub fn detect_xrizer_dir() -> Option<PathBuf> {
    if let Some(override_val) = std::env::var_os(ENV_XRIZER_PATH) {
        if override_val.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(override_val);
        return is_valid_xrizer_dir(&candidate).then_some(candidate);
    }

    let mut candidates: Vec<PathBuf> = STANDARD_XRIZER_SYSTEM_PATHS
        .iter()
        .map(PathBuf::from)
        .collect();
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        candidates.push(xdg_data.join("xrizer"));
    }
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        candidates.push(home.join(".local/share/xrizer"));
    }
    detect_xrizer_dir_from_candidates(&candidates)
}

fn remove_file_if_exists(path: &Path) -> Result<(), OpenXrSwitchError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(OpenXrSwitchError::Io(err)),
    }
}

fn parse_openvr_runtime_first_path(raw: &[u8]) -> Option<PathBuf> {
    let parsed: ParsedOpenVrPathsManifest = serde_json::from_slice(raw).ok()?;
    if parsed.version.unwrap_or(0) == 0 {
        return None;
    }
    let first = parsed
        .runtime?
        .into_iter()
        .find(|entry| !entry.trim().is_empty())?;
    Some(PathBuf::from(first))
}

fn read_active_openvr_runtime_path(openvr_paths_file: &Path) -> Option<PathBuf> {
    let raw = fs::read(openvr_paths_file).ok()?;
    parse_openvr_runtime_first_path(&raw)
}

fn paths_refer_to_same_location(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    matches!(
        (fs::canonicalize(a), fs::canonicalize(b)),
        (Ok(ca), Ok(cb)) if ca == cb
    )
}

fn is_openvr_pointing_to_dir(openvr_paths_file: &Path, target_dir: &Path) -> bool {
    read_active_openvr_runtime_path(openvr_paths_file)
        .is_some_and(|first| paths_refer_to_same_location(&first, target_dir))
}
