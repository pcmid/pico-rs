use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

static PREFS_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 持久化于 `$XDG_CONFIG_HOME/pico-rs/gui.json` 的 `pico-gui` 本地界面偏好。
///
/// 严格只存前端自身交互偏好，不读写或覆盖后台 `pico-agent` 的 `agent_config.json`。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuiPreferences {
    /// `None` 表示尚未询问过首次关窗策略；`Some(true)` 为最小化到托盘；`Some(false)` 为直接退出应用。
    #[serde(default)]
    pub close_to_tray: Option<bool>,
}

/// 解析默认的 `gui.json` 本地配置路径（优先 `$XDG_CONFIG_HOME/pico-rs/gui.json`，其次 `$HOME/.config/pico-rs/gui.json`）。
pub fn default_gui_prefs_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|h| h.join(".config"))
        })
        .map(|dir| dir.join("pico-rs").join("gui.json"))
}

/// 原子持久化存储 `GuiPreferences` 的管理器（支持测试通过自定义路径在 `tempdir` 中完全隔离）。
#[derive(Clone, Debug, Default)]
pub struct GuiPreferencesStore {
    prefs: GuiPreferences,
    path: Option<PathBuf>,
}

impl GuiPreferencesStore {
    pub fn load_default_env() -> Self {
        Self::load_or_default(default_gui_prefs_path())
    }

    pub fn load_or_default(path: Option<PathBuf>) -> Self {
        let mut store = Self {
            prefs: GuiPreferences::default(),
            path,
        };
        let Some(p) = &store.path else {
            return store;
        };
        if let Ok(bytes) = fs::read(p) {
            match serde_json::from_slice::<GuiPreferences>(&bytes) {
                Ok(parsed) => {
                    store.prefs = parsed;
                }
                Err(err) => {
                    tracing::warn!(path = %p.display(), ?err, "failed to parse gui.json; falling back to default preferences");
                }
            }
        }
        store
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn prefs(&self) -> &GuiPreferences {
        &self.prefs
    }

    pub fn close_to_tray(&self) -> Option<bool> {
        self.prefs.close_to_tray
    }

    pub fn close_to_tray_enabled(&self) -> bool {
        self.prefs.close_to_tray.unwrap_or(false)
    }

    pub fn set_close_to_tray(&mut self, value: bool) -> Result<(), std::io::Error> {
        self.prefs.close_to_tray = Some(value);
        self.save_atomic()
    }

    /// 原子写盘（`0o600` 临时文件 + `sync_all` + `rename`），防止异常断电半写损坏。
    pub fn save_atomic(&self) -> Result<(), std::io::Error> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.prefs)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let seq = PREFS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".gui.json.tmp.{}.{}", std::process::id(), seq));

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
}
