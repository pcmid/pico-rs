use std::fs;
use std::path::{Path, PathBuf};

use pico_protocol::config::OpenXrRuntimeChoice;

use super::fs_and_discovery::{
    atomic_replace_symlink, atomic_write_file, capture_backup, detect_steamvr_openxr_manifest,
    detect_xrizer_dir, is_openvr_pointing_to_dir, is_valid_steamvr_manifest_file,
    is_valid_xrizer_dir, openvr_backup_path, openvr_takeover_state_path,
    read_openvr_takeover_state, remove_file_if_exists, resolve_manifest_library_path,
    restore_backup,
};
use super::types::{
    ActiveRuntimeBackup, DefaultOpenXrValidator, OpenVrPathsManifest, OpenVrTakeoverState,
    OpenXrRuntimeBody, OpenXrRuntimeManifest, OpenXrSwitchError, OpenXrSwitchValidator,
    XrizerSource,
};

/// 负责切换 OpenXR `active_runtime.json` 与可选 OpenVR `openvrpaths.vrpath`（`xrizer` 自动接管），
/// 并在写入或校验失败时自动事务回滚原文件/软链。
///
/// 所有路径均可注入，测试中始终指向独立 `TempDir`，绝不触碰宿主机真实 `~/.config/openxr` 与 `~/.config/openvr`。
pub struct OpenXrRuntimeSwitcher {
    pub(super) active_runtime_path: PathBuf,
    pub(super) pico_manifest_path: PathBuf,
    pub(super) pico_library_path: PathBuf,
    pub(super) steamvr_manifest_path: Option<PathBuf>,
    pub(super) openvr_paths_file: Option<PathBuf>,
    pub(super) xrizer_source: XrizerSource,
    pub(super) saved_original: Option<ActiveRuntimeBackup>,
    pub(super) last_restored_original: Option<ActiveRuntimeBackup>,
    pub(super) saved_openvr_original: Option<ActiveRuntimeBackup>,
    pub(super) validator: Box<dyn OpenXrSwitchValidator>,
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

    pub(super) fn resolve_valid_xrizer_dir(&self) -> Option<PathBuf> {
        match &self.xrizer_source {
            XrizerSource::Fixed(opt) => {
                opt.as_ref().filter(|dir| is_valid_xrizer_dir(dir)).cloned()
            }
            XrizerSource::EnvDynamic => detect_xrizer_dir(),
        }
    }

    pub(super) fn takeover_state_path(&self) -> PathBuf {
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
                    target: super::LOG_TARGET,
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
                        target: super::LOG_TARGET,
                        ?rb_err,
                        path = %vrpath.display(),
                        "OpenVR openvrpaths.vrpath rollback failed"
                    );
                }
                if let Err(rb_err) = restore_backup(backup_file, pre_bp) {
                    tracing::error!(
                        target: super::LOG_TARGET,
                        ?rb_err,
                        path = %backup_file.display(),
                        "OpenVR openvrpaths.vrpath backup file rollback failed"
                    );
                }
                if let Err(rb_err) = restore_backup(state_file, pre_state) {
                    tracing::error!(
                        target: super::LOG_TARGET,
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
