use std::fs;
use std::path::{Path, PathBuf};

pub(crate) fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xF900..=0xFAFF
                | 0x3000..=0x303F
                | 0xFF00..=0xFFEF
        )
    })
}

fn collect_rs_files_sorted(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files_sorted(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// 读取指定模块子目录内全部 `.rs` 源码（按路径字典序）及根文件源码，
/// 确保静态源码护栏断言在模块拆分为子文件后完整覆盖所有源码。
pub(crate) fn read_module_sources(manifest_dir: &Path, root_rel: &str, subdir_rel: &str) -> String {
    let mut out = String::new();
    let subdir = manifest_dir.join(subdir_rel);
    if subdir.is_dir() {
        let mut files = Vec::new();
        collect_rs_files_sorted(&subdir, &mut files);
        assert!(
            !files.is_empty(),
            "expected split module files under {}",
            subdir.display()
        );
        for file in files {
            out.push_str(&fs::read_to_string(&file).unwrap());
            out.push('\n');
        }
    }
    out.push_str(&fs::read_to_string(manifest_dir.join(root_rel)).unwrap());
    out
}

/// 读取 `src/ui/mod.rs` 及其拆分出的私有 `src/ui/panel.rs` 与 `src/ui/panel/*.rs` 全部源码。
pub(crate) fn read_ui_mod_sources(manifest_dir: &Path) -> String {
    let mut out = String::new();
    let panel_root = manifest_dir.join("src/ui/panel.rs");
    if panel_root.is_file() {
        out.push_str(&fs::read_to_string(&panel_root).unwrap());
        out.push('\n');
    }
    out.push_str(&read_module_sources(
        manifest_dir,
        "src/ui/mod.rs",
        "src/ui/panel",
    ));
    out
}
