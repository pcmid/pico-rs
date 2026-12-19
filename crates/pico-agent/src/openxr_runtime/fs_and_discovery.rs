use std::fs;
use std::io::Write;
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::types::{
    ActiveRuntimeBackup, ENV_STEAMVR_OPENXR_MANIFEST, ENV_XRIZER_PATH, OpenVrTakeoverState,
    OpenXrRuntimeManifest, OpenXrSwitchError, ParsedOpenVrPathsManifest,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const STEAMVR_RELATIVE_MANIFEST: &str = "steamapps/common/SteamVR/steamxr_linux64.json";
const MAX_LIBRARY_FOLDERS_VDF_BYTES: u64 = 256 * 1024;
const STANDARD_XRIZER_SYSTEM_PATHS: &[&str] = &[
    "/opt/xrizer",
    "/usr/local/lib/xrizer",
    "/usr/lib/xrizer",
    "/usr/share/xrizer",
];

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

pub(super) fn atomic_write_file(path: &Path, contents: &[u8]) -> Result<(), OpenXrSwitchError> {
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

pub(super) fn atomic_replace_symlink(
    link_path: &Path,
    target: &Path,
) -> Result<(), OpenXrSwitchError> {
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

pub(super) fn resolve_real_manifest_path(manifest_path: &Path) -> PathBuf {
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

pub(super) fn resolve_manifest_library_path(
    manifest_path: &Path,
    raw_library_path: &str,
) -> PathBuf {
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

pub(super) fn read_openvr_takeover_state(path: &Path) -> Option<OpenVrTakeoverState> {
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

pub(super) fn remove_file_if_exists(path: &Path) -> Result<(), OpenXrSwitchError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(OpenXrSwitchError::Io(err)),
    }
}

pub(super) fn parse_openvr_runtime_first_path(raw: &[u8]) -> Option<PathBuf> {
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

pub(super) fn read_active_openvr_runtime_path(openvr_paths_file: &Path) -> Option<PathBuf> {
    let raw = fs::read(openvr_paths_file).ok()?;
    parse_openvr_runtime_first_path(&raw)
}

pub(super) fn paths_refer_to_same_location(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    matches!(
        (fs::canonicalize(a), fs::canonicalize(b)),
        (Ok(ca), Ok(cb)) if ca == cb
    )
}

pub(super) fn is_openvr_pointing_to_dir(openvr_paths_file: &Path, target_dir: &Path) -> bool {
    read_active_openvr_runtime_path(openvr_paths_file)
        .is_some_and(|first| paths_refer_to_same_location(&first, target_dir))
}
