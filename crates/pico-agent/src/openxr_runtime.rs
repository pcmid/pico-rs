mod fs_and_discovery;
mod state_probe;
mod switcher;
mod types;

const LOG_TARGET: &str = module_path!();

pub use self::fs_and_discovery::{
    capture_backup, detect_steamvr_openxr_manifest, detect_steamvr_openxr_manifest_from_roots,
    detect_xrizer_dir, detect_xrizer_dir_from_candidates, is_valid_steamvr_manifest_file,
    is_valid_xrizer_dir, openvr_backup_path, openvr_takeover_state_path, restore_backup,
};
pub use self::switcher::OpenXrRuntimeSwitcher;
pub use self::types::{
    ActiveRuntimeBackup, DefaultOpenXrValidator, ENV_STEAMVR_OPENXR_MANIFEST, ENV_XRIZER_PATH,
    OpenXrSwitchError, OpenXrSwitchValidator,
};
