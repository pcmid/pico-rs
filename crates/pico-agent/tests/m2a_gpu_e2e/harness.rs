use std::ffi::c_char;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use openxr_sys::{Posef, Quaternionf, Vector3f};
use pico_agent::audio::AudioIoBackend;
use pico_agent::clipboard::{ClipboardBackend, ClipboardError};
use pico_agent::tray::{TrayBackend, TrayMenuSnapshot};
use pico_protocol::clipboard::{NormalizedClipboard, RawClipboardCandidate};

use crate::bitstream_verifier::DecodedRgbFrame;

pub(crate) static GPU_E2E_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// =============================================================================
// 公共测试辅助：无污染隔离探针与四象限特征校验图
// =============================================================================

#[derive(Debug, Default)]
pub(crate) struct NullAudioBackend;
impl AudioIoBackend for NullAudioBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn stop_streams(&mut self) {}
}

#[derive(Debug, Default)]
pub(crate) struct NullClipboardBackend;
impl ClipboardBackend for NullClipboardBackend {
    fn is_available(&self) -> bool {
        false
    }
    fn read_candidates(&self) -> Result<Vec<RawClipboardCandidate>, ClipboardError> {
        Ok(Vec::new())
    }
    fn write_normalized(&self, _content: &NormalizedClipboard) -> Result<(), ClipboardError> {
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(crate) struct NullTrayBackend;
impl TrayBackend for NullTrayBackend {
    fn is_host_registered(&self) -> bool {
        false
    }
    fn update_menu(&mut self, _snapshot: &TrayMenuSnapshot) {}
}

pub(crate) fn build_four_quadrant_rgba(width: u32, height: u32, frame_idx: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    let hw = width / 2;
    let hh = height / 2;
    let marker_x = (width / 2).saturating_sub(12) + (frame_idx % 6) * 4;
    let marker_y = (height / 2).saturating_sub(4);

    for y in 0..height {
        for x in 0..width {
            let off = ((y as usize) * (width as usize) + (x as usize)) * 4;
            let (r, g, b) =
                if x >= marker_x && x < marker_x + 4 && y >= marker_y && y < marker_y + 8 {
                    (245u8, 245u8, 245u8)
                } else if y < hh && x < hw {
                    (235u8, 30u8, 30u8)
                } else if y < hh && x >= hw {
                    (30u8, 225u8, 40u8)
                } else if y >= hh && x < hw {
                    (30u8, 60u8, 235u8)
                } else {
                    (235u8, 225u8, 35u8)
                };
            pixels[off] = r;
            pixels[off + 1] = g;
            pixels[off + 2] = b;
            pixels[off + 3] = 255;
        }
    }
    pixels
}

pub(crate) fn assert_quadrant_colors(frame: &DecodedRgbFrame, label: &str) {
    let w = frame.width;
    let h = frame.height;
    let tl = frame.region_mean_rgb(w / 10, h / 10, w * 4 / 10, h * 4 / 10);
    let tr = frame.region_mean_rgb(w * 6 / 10, h / 10, w * 9 / 10, h * 4 / 10);
    let bl = frame.region_mean_rgb(w / 10, h * 6 / 10, w * 4 / 10, h * 9 / 10);
    let br = frame.region_mean_rgb(w * 6 / 10, h * 6 / 10, w * 9 / 10, h * 9 / 10);

    eprintln!(
        "[{label}] decoded {w}x{h} quadrant RGB means: TL(Red)={tl:.1?} TR(Green)={tr:.1?} BL(Blue)={bl:.1?} BR(Yellow)={br:.1?}",
    );

    assert!(
        tl[0] > 180.0 && tl[1] < 85.0 && tl[2] < 85.0,
        "[{label}] 左上红象限颜色偏差过大: {tl:?}"
    );
    assert!(
        tr[1] > 175.0 && tr[0] < 85.0 && tr[2] < 95.0,
        "[{label}] 右上绿象限颜色偏差过大: {tr:?}"
    );
    assert!(
        bl[2] > 180.0 && bl[0] < 85.0 && bl[1] < 110.0,
        "[{label}] 左下蓝象限颜色偏差过大: {bl:?}"
    );
    assert!(
        br[0] > 180.0 && br[1] > 175.0 && br[2] < 95.0,
        "[{label}] 右下黄象限颜色偏差过大: {br:?}"
    );
}

pub(crate) fn fixed_cstr<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (i, b) in s.bytes().take(N.saturating_sub(1)).enumerate() {
        buf[i] = b as c_char;
    }
    buf
}

pub(crate) fn identity_xr_pose() -> Posef {
    Posef {
        orientation: Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: Vector3f {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

pub(crate) fn infer_target_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    for anc in exe.ancestors() {
        if anc
            .file_name()
            .is_some_and(|n| n == "debug" || n == "release")
        {
            return anc.parent().map(Path::to_path_buf);
        }
    }
    None
}

pub(crate) fn locate_or_build_cdylib() -> PathBuf {
    let exe = std::env::current_exe().expect("无法获取当前测试可执行文件路径");
    let workspace_target = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let workspace_cdylib = workspace_target.join("debug").join("libopenxr_pico.so");
    if workspace_cdylib.is_file() {
        return workspace_cdylib;
    }

    let mut cmd = Command::new(env!("CARGO"));
    cmd.args(["build", "-p", "pico-openxr", "--lib", "--locked"]);
    let status = cmd.status().expect("构建 pico-openxr cdylib 失败");
    assert!(status.success(), "构建 pico-openxr cdylib 返回非零状态");
    if workspace_cdylib.is_file() {
        return workspace_cdylib;
    }

    let find_existing = || -> Vec<(SystemTime, PathBuf)> {
        let mut out = Vec::new();
        let mut roots: Vec<PathBuf> = exe.ancestors().skip(1).map(Path::to_path_buf).collect();
        if let Some(tdir) = infer_target_dir_from_exe(&exe) {
            roots.push(tdir.join("debug"));
        }
        for root in roots {
            let direct = root.join("libopenxr_pico.so");
            if direct.is_file()
                && let Ok(meta) = fs::metadata(&direct)
                && let Ok(mt) = meta.modified()
            {
                out.push((mt, direct));
            }
            if let Ok(entries) = fs::read_dir(root.join("deps")) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_file()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("libopenxr_pico") && n.ends_with(".so"))
                        && let Ok(meta) = fs::metadata(&p)
                        && let Ok(mt) = meta.modified()
                    {
                        out.push((mt, p));
                    }
                }
            }
        }
        out
    };

    find_existing()
        .into_iter()
        .max_by(|(t1, p1), (t2, p2)| t1.cmp(t2).then_with(|| p1.cmp(p2)))
        .map(|(_, p)| p)
        .expect("未找到编译产出的 libopenxr_pico.so")
}

pub(crate) fn count_fds_matching(needle: &str) -> usize {
    fs::read_dir("/proc/self/fd")
        .expect("读取 /proc/self/fd 失败")
        .flatten()
        .filter(|entry| {
            fs::read_link(entry.path())
                .ok()
                .is_some_and(|target| target.to_string_lossy().contains(needle))
        })
        .count()
}

pub(crate) fn assert_non_blank_desktop_frame(frame: &DecodedRgbFrame, label: &str) {
    let pixel_count = (frame.width as usize) * (frame.height as usize);
    assert!(pixel_count > 0 && frame.rgb24.len() == pixel_count * 3);
    let mut sum = [0u64; 3];
    let mut min_luma = 255u8;
    let mut max_luma = 0u8;
    let mut non_zero_pixels = 0usize;
    for chunk in frame.rgb24.as_chunks::<3>().0 {
        sum[0] += u64::from(chunk[0]);
        sum[1] += u64::from(chunk[1]);
        sum[2] += u64::from(chunk[2]);
        let luma = ((u16::from(chunk[0]) * 54
            + u16::from(chunk[1]) * 183
            + u16::from(chunk[2]) * 19)
            >> 8) as u8;
        min_luma = min_luma.min(luma);
        max_luma = max_luma.max(luma);
        if chunk[0] > 4 || chunk[1] > 4 || chunk[2] > 4 {
            non_zero_pixels += 1;
        }
    }
    let mean = [
        sum[0] as f64 / pixel_count as f64,
        sum[1] as f64 / pixel_count as f64,
        sum[2] as f64 / pixel_count as f64,
    ];
    eprintln!(
        "[{label}] decoded {}x{} desktop frame: mean_rgb={mean:.1?} luma_range=[{min_luma}..{max_luma}] non_black={non_zero_pixels}/{pixel_count}",
        frame.width, frame.height
    );
    assert!(
        non_zero_pixels > pixel_count / 50 && max_luma > 10,
        "[{label}] 桌面解码画面疑似全黑/无效: mean={mean:?}, luma=[{min_luma}..{max_luma}], non_black={non_zero_pixels}"
    );
}
