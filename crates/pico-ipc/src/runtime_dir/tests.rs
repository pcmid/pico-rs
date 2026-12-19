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
