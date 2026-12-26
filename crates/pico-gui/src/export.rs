use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use pico_ipc::control::DaemonStateView;
use pico_ipc::time::WallUnixMs;
use serde::Serialize;

use crate::state::{LogViewerState, log_level_short};

/// Format a Unix millisecond timestamp as local `YYYYMMDD-HHMMSS` (falls back to Unix seconds).
pub fn format_export_timestamp(unix_ms: u64) -> String {
    let secs = (unix_ms / 1_000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm` are valid stack addresses; `localtime_r` is thread-safe.
    let ok = unsafe { !libc::localtime_r(&secs, &raw mut tm).is_null() };
    if ok {
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    } else {
        format!("{secs}")
    }
}

pub fn format_export_filename(unix_ms: u64) -> String {
    format!("pico-connect-logs-{}.log", format_export_timestamp(unix_ms))
}

/// Complete local diagnostic export payload containing the full `DaemonStateView` without
/// field stripping or redaction so host troubleshooting has every diagnostic field intact.
#[derive(Serialize)]
struct DiagnosticExportSnapshot<'a> {
    app_version: &'static str,
    exported_at_unix_ms: u64,
    daemon_state: &'a DaemonStateView,
}

/// Build the full plain-text English local diagnostic report (complete `DaemonStateView` +
/// in-memory diagnostic log ring buffer).
pub fn build_diagnostic_export_content(
    state: &DaemonStateView,
    logs: &LogViewerState,
    exported_at_ms: u64,
) -> String {
    let snapshot = DiagnosticExportSnapshot {
        app_version: env!("CARGO_PKG_VERSION"),
        exported_at_unix_ms: exported_at_ms,
        daemon_state: state,
    };

    let mut out = String::with_capacity(4096);
    let _ = writeln!(
        out,
        "=== PICO Connect (pico-rs) Local Diagnostic Log & Daemon State Snapshot ==="
    );
    let _ = writeln!(
        out,
        "Exported At: {}",
        format_export_timestamp(exported_at_ms)
    );
    let _ = writeln!(out, "App Version: V{}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(
        out,
        "Log Summary: buffered={} | server_dropped={} | ui_dropped={}",
        logs.total_entries(),
        logs.server_dropped_logs,
        logs.client_dropped_logs
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "--- Daemon State Snapshot (DaemonStateView) ---");
    match serde_json::to_string_pretty(&snapshot) {
        Ok(pretty) => {
            out.push_str(&pretty);
            out.push('\n');
        }
        Err(err) => {
            let _ = writeln!(out, "Failed to serialize daemon state snapshot: {err}");
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "--- Live Diagnostic Log Buffer ---");
    if logs.total_entries() == 0 {
        let _ = writeln!(out, "(no buffered diagnostic log entries)");
    } else {
        for entry in logs.all_entries() {
            let secs = entry.timestamp.as_ms() / 1_000;
            let ms = entry.timestamp.as_ms() % 1_000;
            let _ = writeln!(
                out,
                "[{secs}.{ms:03}] [{:5}] [{}] {}",
                log_level_short(entry.level),
                entry.target,
                entry.message
            );
        }
    }
    out
}

/// Resolve default export directory candidates: `~/Desktop` first, then
/// `$XDG_STATE_HOME/pico-rs/exports/` (or `$HOME/.local/state/pico-rs/exports/`).
pub fn default_export_dir_candidates() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let desktop = home.join("Desktop");
        if desktop.is_dir() {
            dirs.push(desktop);
        }
    }
    let state_base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|h| h.join(".local").join("state"))
        });
    if let Some(base) = state_base {
        dirs.push(base.join("pico-rs").join("exports"));
    }
    dirs
}

/// Write the in-memory diagnostic logs and full `DaemonStateView` snapshot to a timestamped
/// `.log` file.
///
/// - When `target_dir_override = Some(dir)` is supplied, writes only to that directory (used by
///   unit tests with `tempdir` isolation).
/// - Otherwise writes to `~/Desktop` if available, falling back to `$XDG_STATE_HOME/pico-rs/exports/`.
pub fn export_local_diagnostic_logs(
    state: &DaemonStateView,
    logs: &LogViewerState,
    target_dir_override: Option<&Path>,
) -> Result<PathBuf, String> {
    let now_ms = WallUnixMs::now().as_ms();
    let filename = format_export_filename(now_ms);
    let content = build_diagnostic_export_content(state, logs, now_ms);

    if let Some(dir) = target_dir_override {
        return write_export_file(dir, &filename, &content);
    }

    let candidates = default_export_dir_candidates();
    if candidates.is_empty() {
        return Err(
            "failed to locate an export directory (neither HOME nor XDG_STATE_HOME is set)"
                .to_owned(),
        );
    }

    let mut last_err = String::new();
    for dir in candidates {
        match write_export_file(&dir, &filename, &content) {
            Ok(path) => return Ok(path),
            Err(err) => {
                last_err = err;
            }
        }
    }
    Err(last_err)
}

fn write_export_file(dir: &Path, filename: &str, content: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(dir)
        .map_err(|err| format!("failed to create export directory {}: {err}", dir.display()))?;
    let target = dir.join(filename);
    fs::write(&target, content.as_bytes()).map_err(|err| {
        format!(
            "failed to write diagnostic log file {}: {err}",
            target.display()
        )
    })?;
    Ok(target)
}

/// Standard system documentation directories probed after `$PWD/docs` and executable ancestors.
pub const STANDARD_LOCAL_DOCS_DIRS: &[&str] =
    &["/usr/share/doc/pico-rs", "/usr/share/doc/pico-rs-git"];

/// Locate the local documentation directory for the Help Center card:
/// 1. `$PWD/docs`
/// 2. Up to 5 ancestor directories of the current executable containing `docs/`
/// 3. Standard system documentation directories (`/usr/share/doc/pico-rs`, `/usr/share/doc/pico-rs-git`)
pub fn resolve_local_docs_dir() -> Option<PathBuf> {
    resolve_local_docs_dir_with(
        std::env::current_dir().ok().as_deref(),
        std::env::current_exe().ok().as_deref(),
        STANDARD_LOCAL_DOCS_DIRS,
    )
}

/// Pure dependency-injected version of [`resolve_local_docs_dir`] for deterministic isolated tests.
pub fn resolve_local_docs_dir_with<P: AsRef<Path>>(
    cwd: Option<&Path>,
    current_exe: Option<&Path>,
    system_candidates: &[P],
) -> Option<PathBuf> {
    if let Some(dir) = cwd {
        let candidate = dir.join("docs");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    if let Some(exe) = current_exe {
        for ancestor in exe.ancestors().skip(1).take(5) {
            let candidate = ancestor.join("docs");
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    system_candidates
        .iter()
        .map(AsRef::as_ref)
        .find(|dir| dir.is_dir())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs as unix_fs;

    use super::{STANDARD_LOCAL_DOCS_DIRS, resolve_local_docs_dir_with};

    #[test]
    fn standard_local_docs_dirs_match_expected_order() {
        assert_eq!(
            STANDARD_LOCAL_DOCS_DIRS,
            &["/usr/share/doc/pico-rs", "/usr/share/doc/pico-rs-git"]
        );
    }

    #[test]
    fn resolve_local_docs_dir_probes_cwd_ancestors_then_standard_system_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd_root = tmp.path().join("cwd");
        let cwd_docs = cwd_root.join("docs");
        let repo_root = tmp.path().join("repo");
        let repo_docs = repo_root.join("docs");
        let exe_path = repo_root.join("target/release/pico-gui");
        let sys_docs_primary = tmp.path().join("usr/share/doc/pico-rs");
        let sys_docs_git = tmp.path().join("usr/share/doc/pico-rs-git");

        fs::create_dir_all(&cwd_docs).unwrap();
        fs::create_dir_all(&repo_docs).unwrap();
        fs::create_dir_all(exe_path.parent().unwrap()).unwrap();
        fs::create_dir_all(&sys_docs_primary).unwrap();
        fs::create_dir_all(&sys_docs_git).unwrap();

        let system_candidates = vec![sys_docs_primary.clone(), sys_docs_git.clone()];

        // 1) $PWD/docs 最高优先
        assert_eq!(
            resolve_local_docs_dir_with(Some(&cwd_root), Some(&exe_path), &system_candidates),
            Some(cwd_docs.clone())
        );

        // 2) $PWD/docs 不是目录（普通文件）或缺失时，回落至 exe 祖先目录 docs/
        fs::remove_dir(&cwd_docs).unwrap();
        fs::write(&cwd_docs, b"not-a-dir").unwrap();
        assert_eq!(
            resolve_local_docs_dir_with(Some(&cwd_root), Some(&exe_path), &system_candidates),
            Some(repo_docs.clone())
        );
        fs::remove_file(&cwd_docs).unwrap();

        // 3) exe 祖先目录 docs/ 不存在时，按顺序命中标准系统文档目录 (/usr/share/doc/pico-rs)
        fs::remove_dir(&repo_docs).unwrap();
        assert_eq!(
            resolve_local_docs_dir_with(Some(&cwd_root), Some(&exe_path), &system_candidates),
            Some(sys_docs_primary.clone())
        );

        // 4) 首个系统目录不是目录（普通文件）或缺失时，回落至 /usr/share/doc/pico-rs-git
        fs::remove_dir(&sys_docs_primary).unwrap();
        fs::write(&sys_docs_primary, b"not-a-dir").unwrap();
        assert_eq!(
            resolve_local_docs_dir_with(Some(&cwd_root), Some(&exe_path), &system_candidates),
            Some(sys_docs_git.clone())
        );
        fs::remove_file(&sys_docs_primary).unwrap();

        // 5) 系统文档目录为指向真实目录的软链时同样有效
        let real_doc_dir = tmp.path().join("real-docs");
        fs::create_dir_all(&real_doc_dir).unwrap();
        unix_fs::symlink(&real_doc_dir, &sys_docs_primary).unwrap();
        assert_eq!(
            resolve_local_docs_dir_with(Some(&cwd_root), Some(&exe_path), &system_candidates),
            Some(sys_docs_primary.clone())
        );
        fs::remove_file(&sys_docs_primary).unwrap();

        // 6) exe 祖先层级超过 5 级时跳过祖先，继续命中系统文档目录
        let deep_root = tmp.path().join("deep");
        fs::create_dir_all(deep_root.join("docs")).unwrap();
        let deep_exe = deep_root.join("a/b/c/d/e/pico-gui");
        assert_eq!(
            resolve_local_docs_dir_with(Some(&cwd_root), Some(&deep_exe), &system_candidates),
            Some(sys_docs_git.clone())
        );

        // 7) 全部路径均不存在时返回 None
        fs::remove_dir(&sys_docs_git).unwrap();
        assert_eq!(
            resolve_local_docs_dir_with(Some(&cwd_root), Some(&exe_path), &system_candidates),
            None
        );
        assert_eq!(
            resolve_local_docs_dir_with(None, None, &system_candidates),
            None
        );
    }
}
