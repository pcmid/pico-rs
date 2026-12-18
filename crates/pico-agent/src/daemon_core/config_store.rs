use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pico_ipc::control::{HostConnectPolicyView, StreamingSettings, UiLanguagePreference};
use pico_protocol::config::{HostConnectPolicy, OpenXrRuntimeChoice};
use serde::{Deserialize, Serialize};

static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PersistedHostConfig {
    streaming: StreamingSettings,
    connect_policy: HostConnectPolicy,
    #[serde(default)]
    ui_language: UiLanguagePreference,
    #[serde(default)]
    openxr_preferred_runtime: Option<OpenXrRuntimeChoice>,
}

#[derive(Clone, Debug, Default)]
pub struct HostConfigStore {
    pub streaming: StreamingSettings,
    pub connect_policy: HostConnectPolicy,
    pub ui_language: UiLanguagePreference,
    pub manual_detect_endpoint: Option<String>,
    config_path: Option<PathBuf>,
    loaded_from_disk: bool,
    openxr_preferred_runtime: Option<OpenXrRuntimeChoice>,
}

impl HostConfigStore {
    pub fn load_or_default(path: PathBuf) -> Result<Self, std::io::Error> {
        let mut store = Self {
            config_path: Some(path.clone()),
            ..Self::default()
        };
        match fs::read(&path) {
            Ok(bytes) => {
                match serde_json::from_slice::<serde_json::Value>(&bytes).and_then(|raw| {
                    let parsed = serde_json::from_value::<PersistedHostConfig>(raw.clone())?;
                    Ok((raw, parsed))
                }) {
                    Ok((raw, parsed)) => {
                        if parsed.streaming.validate().is_ok() {
                            let has_new_field = raw
                                .as_object()
                                .is_some_and(|obj| obj.contains_key("openxr_preferred_runtime"));
                            store.openxr_preferred_runtime = if has_new_field {
                                parsed.openxr_preferred_runtime
                            } else {
                                let legacy_configured = raw
                                    .get("openxr_runtime_configured")
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                let legacy_game_runtime = raw
                                    .get("streaming")
                                    .and_then(|s| s.get("game_runtime"))
                                    .and_then(|v| {
                                        serde_json::from_value::<OpenXrRuntimeChoice>(v.clone())
                                            .ok()
                                    });
                                if legacy_game_runtime == Some(OpenXrRuntimeChoice::OpenXr) {
                                    Some(OpenXrRuntimeChoice::OpenXr)
                                } else if legacy_configured {
                                    Some(
                                        legacy_game_runtime.unwrap_or(OpenXrRuntimeChoice::SteamXr),
                                    )
                                } else {
                                    None
                                }
                            };
                            store.streaming = parsed.streaming;
                            store.connect_policy = parsed.connect_policy;
                            store.ui_language = parsed.ui_language;
                            store.loaded_from_disk = true;
                        } else {
                            tracing::warn!(
                                path = %path.display(),
                                "persisted config validation failed; falling back to defaults"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            ?err,
                            "persisted config JSON parse failed; falling back to defaults"
                        );
                    }
                }
                Ok(store)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(store),
            Err(err) => Err(err),
        }
    }

    pub fn set_config_path(&mut self, path: Option<PathBuf>) {
        self.config_path = path;
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    pub const fn loaded_from_disk(&self) -> bool {
        self.loaded_from_disk
    }

    pub const fn openxr_preferred_runtime(&self) -> Option<OpenXrRuntimeChoice> {
        self.openxr_preferred_runtime
    }

    pub fn set_openxr_preferred_runtime(&mut self, pref: Option<OpenXrRuntimeChoice>) {
        self.openxr_preferred_runtime = pref;
    }

    /// 原子写盘持久化（临时文件 + `0o600` 权限 + `sync_all` + `rename`），防止崩溃半写损坏。
    pub fn save_atomic(&self) -> Result<(), std::io::Error> {
        let Some(path) = &self.config_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let persisted = PersistedHostConfig {
            streaming: self.streaming.clone(),
            connect_policy: self.connect_policy.clone(),
            ui_language: self.ui_language,
            openxr_preferred_runtime: self.openxr_preferred_runtime,
        };
        let bytes = serde_json::to_vec_pretty(&persisted)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let seq = CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".host_config.tmp.{}.{}", std::process::id(), seq));

        let write_res = (|| -> Result<(), std::io::Error> {
            let mut file = fs::File::create(&tmp_path)?;
            file.set_permissions(PermissionsExt::from_mode(0o600))?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&tmp_path, path)?;
            Ok(())
        })();

        if write_res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_res
    }

    pub fn sanitized_policy_view(&self) -> HostConnectPolicyView {
        HostConnectPolicyView {
            confirm_wireless_connect: self.connect_policy.confirm_wireless_connect,
            auto_connect: self.connect_policy.auto_connect,
            auto_km_reverse_control: self.connect_policy.auto_km_reverse_control,
        }
    }
}
