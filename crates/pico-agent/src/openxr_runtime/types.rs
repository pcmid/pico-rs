use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::fs_and_discovery::resolve_manifest_library_path;

/// 环境变量覆盖：显式指定写入 OpenXR manifest 的 `libopenxr_pico.so` 路径。
/// 未设置或仅含空白字符时忽略覆盖，按默认探测顺序自动查找。
pub const ENV_PICO_OPENXR_LIBRARY_PATH: &str = "PICO_OPENXR_LIBRARY_PATH";
/// 环境变量覆盖：显式指定 SteamVR 的 OpenXR 清单路径（`steamxr_linux64.json`）。
/// 设为空字符串 `""` 时禁用自动探测（便于无污染隔离测试）。
pub const ENV_STEAMVR_OPENXR_MANIFEST: &str = "PICO_STEAMVR_OPENXR_MANIFEST";
/// 环境变量覆盖：显式指定 `xrizer` 安装目录（如 `/opt/xrizer`）。
/// 设为空字符串 `""` 时禁用自动探测（便于无污染隔离测试）。
pub const ENV_XRIZER_PATH: &str = "PICO_XRIZER_PATH";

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
pub(super) struct OpenXrRuntimeManifest {
    pub(super) file_format_version: String,
    pub(super) runtime: OpenXrRuntimeBody,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OpenXrRuntimeBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
    pub(super) library_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OpenVrPathsManifest {
    pub(super) jsonid: String,
    pub(super) runtime: Vec<String>,
    pub(super) version: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ParsedOpenVrPathsManifest {
    pub(super) version: Option<u64>,
    pub(super) runtime: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OpenVrTakeoverState {
    pub(super) had_original_file: bool,
    pub(super) written_xrizer_dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum XrizerSource {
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
