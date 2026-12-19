use std::fs;
use std::path::Path;

use pico_ipc::control::OpenXrRuntimeActivationView;
use pico_protocol::config::OpenXrRuntimeChoice;

use super::fs_and_discovery::{
    is_openvr_pointing_to_dir, is_valid_steamvr_manifest_file, openvr_backup_path,
    parse_openvr_runtime_first_path, paths_refer_to_same_location, read_active_openvr_runtime_path,
    read_openvr_takeover_state, resolve_manifest_library_path, resolve_real_manifest_path,
};
use super::switcher::OpenXrRuntimeSwitcher;
use super::types::{ActiveRuntimeBackup, OpenXrRuntimeManifest};

impl OpenXrRuntimeSwitcher {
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

    pub(super) fn is_non_pico_backup(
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

    pub(super) fn has_restorable_original(&self) -> bool {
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

    pub(super) fn is_openvr_backup_pointing_to_dir(
        backup: &ActiveRuntimeBackup,
        target_dir: &Path,
    ) -> bool {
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
}
