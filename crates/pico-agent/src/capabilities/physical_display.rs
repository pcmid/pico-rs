use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use pico_protocol::messages::{DisplayInfo, DisplayResolution, DisplayType};

use super::wayland_probe::{
    WaylandProbeScope, probe_wayland_socket_scoped, resolve_wayland_socket_from_env,
};

// =============================================================================
// 4. 真实物理显示器模式探测（Wayland `wl_output` + `/sys/class/drm/card*-*/modes`）
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalDisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalDisplayInfo {
    pub display_id: String,
    pub connector_name: String,
    pub display_name: String,
    pub native_width: u32,
    pub native_height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub stream_width: u32,
    pub stream_height: u32,
    pub refresh_hz: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub rotation_clockwise_degree: i32,
    pub main_display: bool,
    pub modes: Vec<PhysicalDisplayMode>,
}

/// 物理桌面串流上报与协商帧率上限（对应 4K@60Hz / 81,920 kbps，避免高刷物理屏协商出 4K120 压爆硬编）。
pub const PHYSICAL_DESKTOP_MAX_STREAM_FPS: u32 = 60;
/// 虚拟屏串流协商帧率上限（保持最高 90 Hz）。
pub const VIRTUAL_DESKTOP_MAX_STREAM_FPS: u32 = 90;

/// 按物理屏 / 虚拟屏分类将桌面串流帧率钳制到合法区间（物理屏 30..=60 Hz，虚拟屏 30..=90 Hz）。
pub const fn clamp_desktop_stream_fps(requested_fps: u32, is_virtual: bool) -> u32 {
    let max_fps = if is_virtual {
        VIRTUAL_DESKTOP_MAX_STREAM_FPS
    } else {
        PHYSICAL_DESKTOP_MAX_STREAM_FPS
    };
    let floored = if requested_fps < 30 {
        30
    } else {
        requested_fps
    };
    if floored > max_fps { max_fps } else { floored }
}

/// Physical display ID range: strictly 9-digit non-zero decimal (`100_000_001..=499_999_999`).
/// Losslessly parses as `u64`/`u32` and fits inside the 10-byte NUL-terminated `display_id_nul`
/// wire slot of `UpdateDesktopStreamingStatisticsEvent` (`9 digits + '\0' == 10 bytes`).
const PHYSICAL_DISPLAY_ID_BASE: u64 = 100_000_001;
const PHYSICAL_DISPLAY_ID_SPAN: u64 = 399_999_999;

/// Virtual display ID range: strictly 9-digit non-zero decimal (`500_000_001..=999_999_999`),
/// disjoint from physical display IDs while also fitting the 10-byte NUL-terminated wire slot.
const VIRTUAL_DISPLAY_ID_BASE: u64 = 500_000_001;
const VIRTUAL_DISPLAY_ID_SPAN: u64 = 499_999_999;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Derive a deterministic, unique, non-zero 9-digit decimal wire `display_id` for a physical
/// display connector name (e.g. `"DP-1"` -> `"312458901"`).
pub fn stable_physical_display_id(
    connector_name: &str,
    used_ids: &mut std::collections::BTreeSet<String>,
) -> String {
    let normalized = connector_name.trim();
    let seed = if normalized.is_empty() {
        b"PrimaryDisplay".as_slice()
    } else {
        normalized.as_bytes()
    };
    let mut offset = fnv1a_64(seed) % PHYSICAL_DISPLAY_ID_SPAN;
    loop {
        let candidate = (PHYSICAL_DISPLAY_ID_BASE + offset).to_string();
        if used_ids.insert(candidate.clone()) {
            return candidate;
        }
        offset = (offset + 1) % PHYSICAL_DISPLAY_ID_SPAN;
    }
}

/// Derive a deterministic, unique, non-zero 9-digit decimal wire `display_id` for a dynamic
/// virtual display slot (`session_gen`, `seq`).
pub fn stable_virtual_display_id(
    session_gen: u64,
    seq: u32,
    used_ids: &std::collections::BTreeSet<String>,
) -> String {
    let mut seed = [0u8; 12];
    seed[..8].copy_from_slice(&session_gen.to_le_bytes());
    seed[8..12].copy_from_slice(&seq.to_le_bytes());
    let mut offset = fnv1a_64(&seed) % VIRTUAL_DISPLAY_ID_SPAN;
    loop {
        let candidate = (VIRTUAL_DISPLAY_ID_BASE + offset).to_string();
        if !used_ids.contains(&candidate) {
            return candidate;
        }
        offset = (offset + 1) % VIRTUAL_DISPLAY_ID_SPAN;
    }
}

impl PhysicalDisplayInfo {
    /// 纯无头环境（既无 Wayland 也无已连接 DRM 输出）下的安全确定性兜底物理屏描述。
    pub fn headless_fallback() -> Self {
        let mut used = std::collections::BTreeSet::new();
        let display_id = stable_physical_display_id("PrimaryDisplay", &mut used);
        Self {
            display_id,
            connector_name: "PrimaryDisplay".to_owned(),
            display_name: "PrimaryDisplay".to_owned(),
            native_width: 1920,
            native_height: 1080,
            logical_width: 1920,
            logical_height: 1080,
            stream_width: 1920,
            stream_height: 1080,
            refresh_hz: 60,
            origin_x: 0,
            origin_y: 0,
            rotation_clockwise_degree: 0,
            main_display: true,
            modes: vec![PhysicalDisplayMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            }],
        }
    }

    pub fn effective_logical_width(&self) -> u32 {
        if self.logical_width > 0 {
            self.logical_width
        } else if matches!(self.rotation_clockwise_degree.rem_euclid(360), 90 | 270) {
            self.native_height.max(1)
        } else {
            self.native_width.max(1)
        }
    }

    pub fn effective_logical_height(&self) -> u32 {
        if self.logical_height > 0 {
            self.logical_height
        } else if matches!(self.rotation_clockwise_degree.rem_euclid(360), 90 | 270) {
            self.native_width.max(1)
        } else {
            self.native_height.max(1)
        }
    }

    /// 转换为阶段 1 实证线缆 `DisplayInfo`（`scale` 恒填 `1.0`，模式列表已去重降序排列）。
    pub fn to_wire_display_info(&self) -> DisplayInfo {
        let mut raw_modes = self.modes.clone();
        raw_modes.push(PhysicalDisplayMode {
            width: self.native_width,
            height: self.native_height,
            refresh_hz: self.refresh_hz,
        });
        raw_modes.push(PhysicalDisplayMode {
            width: self.stream_width,
            height: self.stream_height,
            refresh_hz: self.refresh_hz,
        });
        let deduped = dedup_and_sort_display_modes(raw_modes);
        let resolution_list = deduped
            .into_iter()
            .map(|m| DisplayResolution {
                width: m.width as f32,
                height: m.height as f32,
                scale: 1.0,
            })
            .collect();

        DisplayInfo {
            display_id: self.display_id.clone(),
            display_type: DisplayType::Physical.as_i32(),
            display_name: self.display_name.clone(),
            // 物理桌面串流上报上限设为 60 Hz，与 docs/STAGE2_PROTOCOL_SPEC.md 4K@60Hz / 81,920 kbps 一致
            refresh_rate_khz: self.refresh_hz.clamp(1, PHYSICAL_DESKTOP_MAX_STREAM_FPS),
            main_display: self.main_display,
            connected: true,
            capturable: true,
            origin_x: self.origin_x as f32,
            origin_y: self.origin_y as f32,
            current_resolution: Some(DisplayResolution {
                width: self.stream_width as f32,
                height: self.stream_height as f32,
                scale: 1.0,
            }),
            resolution_list,
            rotation_clockwise_degree: self.rotation_clockwise_degree,
        }
    }
}

/// 按分辨率像素面积、宽、高、刷新率降序排列并按 `(width, height)` 去重（同分辨率保留最高刷新率）。
pub fn dedup_and_sort_display_modes(
    modes: impl IntoIterator<Item = PhysicalDisplayMode>,
) -> Vec<PhysicalDisplayMode> {
    let mut best_by_wh: BTreeMap<(u32, u32), u32> = BTreeMap::new();
    for m in modes {
        if m.width == 0 || m.height == 0 {
            continue;
        }
        let hz = m.refresh_hz.max(1);
        best_by_wh
            .entry((m.width, m.height))
            .and_modify(|prev| {
                if hz > *prev {
                    *prev = hz;
                }
            })
            .or_insert(hz);
    }
    let mut list: Vec<PhysicalDisplayMode> = best_by_wh
        .into_iter()
        .map(|((width, height), refresh_hz)| PhysicalDisplayMode {
            width,
            height,
            refresh_hz,
        })
        .collect();
    list.sort_by(|a, b| {
        let area_a = u64::from(a.width).saturating_mul(u64::from(a.height));
        let area_b = u64::from(b.width).saturating_mul(u64::from(b.height));
        area_b
            .cmp(&area_a)
            .then_with(|| b.width.cmp(&a.width))
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
    });
    list
}

/// 解析 `/sys/class/drm/card*-*/modes` 单行模式文本（如 `"3840x2160"`、`"1920x1080i"`）。
pub fn parse_drm_mode_line(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (w_part, rest) = trimmed.split_once('x')?;
    let width = w_part.parse::<u32>().ok()?;
    let h_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let height = h_digits.parse::<u32>().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// 扫描指定 DRM sysfs 目录下的 `card*-*` 已连接显示器模式列表，按连接器名（如 `DP-2`）聚合。
pub fn probe_drm_connector_modes(drm_dir: &Path) -> BTreeMap<String, Vec<(u32, u32)>> {
    let mut out: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(drm_dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = fname.strip_prefix("card") else {
            continue;
        };
        let Some((card_idx, connector_name)) = rest.split_once('-') else {
            continue;
        };
        if card_idx.is_empty()
            || !card_idx.bytes().all(|b| b.is_ascii_digit())
            || connector_name.is_empty()
        {
            continue;
        }
        let status_path = path.join("status");
        let Ok(status_raw) = fs::read_to_string(&status_path) else {
            continue;
        };
        if status_raw.trim() != "connected" {
            continue;
        }
        let modes_path = path.join("modes");
        let Ok(modes_raw) = fs::read_to_string(&modes_path) else {
            continue;
        };
        let modes: Vec<(u32, u32)> = modes_raw.lines().filter_map(parse_drm_mode_line).collect();
        if !modes.is_empty() {
            out.insert(connector_name.to_owned(), modes);
        }
    }

    out
}

const fn wayland_transform_to_clockwise_deg(transform: i32) -> i32 {
    match transform {
        1 | 5 => 90,
        2 | 6 => 180,
        3 | 7 => 270,
        _ => 0,
    }
}

/// 探测本机真实物理显示器（优先组合当前 `$WAYLAND_DISPLAY` 的 `wl_output` 与 `/sys/class/drm/card*-*/modes`；
/// 纯无头环境下返回确定性兜底屏）。
pub fn probe_physical_displays() -> Vec<PhysicalDisplayInfo> {
    let wl_sock = resolve_wayland_socket_from_env();
    probe_physical_displays_from(wl_sock.as_deref(), Path::new("/sys/class/drm"))
}

/// 可注入 Wayland 套接字路径与 DRM sysfs 目录的物理显示器探测入口（生产与隔离单测共用）。
pub fn probe_physical_displays_from(
    wayland_socket: Option<&Path>,
    drm_dir: &Path,
) -> Vec<PhysicalDisplayInfo> {
    let drm_connectors = probe_drm_connector_modes(drm_dir);
    let wl_outputs = wayland_socket
        .map(|sock| probe_wayland_socket_scoped(sock, WaylandProbeScope::OutputsOnly))
        .map(|r| r.outputs)
        .unwrap_or_default();

    let mut displays = Vec::new();
    let mut used_ids = std::collections::BTreeSet::new();
    if !wl_outputs.is_empty() {
        for (idx, out) in wl_outputs.iter().enumerate() {
            let current_mode = out.preferred_active_mode();

            let connector_name = out
                .name
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if wl_outputs.len() == 1 && drm_connectors.len() == 1 {
                        drm_connectors.keys().next().cloned()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| format!("Output{idx}"));

            let drm_modes_for_conn = drm_connectors.get(&connector_name).or_else(|| {
                if wl_outputs.len() == 1 && drm_connectors.len() == 1 {
                    drm_connectors.values().next()
                } else {
                    None
                }
            });

            let (native_width, native_height, refresh_hz) = if let Some(cur) = current_mode {
                (cur.width, cur.height, cur.refresh_hz.max(1))
            } else if let Some(first_drm) = drm_modes_for_conn.and_then(|v| v.first().copied()) {
                (first_drm.0, first_drm.1, 60)
            } else {
                continue;
            };

            let mut all_modes: Vec<PhysicalDisplayMode> = out
                .modes
                .iter()
                .map(|m| PhysicalDisplayMode {
                    width: m.width,
                    height: m.height,
                    refresh_hz: m.refresh_hz.max(1),
                })
                .collect();
            all_modes.push(PhysicalDisplayMode {
                width: native_width,
                height: native_height,
                refresh_hz,
            });
            if let Some(drm_list) = drm_modes_for_conn {
                for &(w, h) in drm_list {
                    all_modes.push(PhysicalDisplayMode {
                        width: w,
                        height: h,
                        refresh_hz: if w == native_width && h == native_height {
                            refresh_hz
                        } else {
                            60
                        },
                    });
                }
            }
            let modes = dedup_and_sort_display_modes(all_modes);
            let display_name = out
                .name
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if !out.model.trim().is_empty() {
                        Some(out.model.trim().to_owned())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| connector_name.clone());

            let display_id = stable_physical_display_id(&connector_name, &mut used_ids);
            let (origin_x, origin_y, logical_width, logical_height) =
                out.effective_logical_geometry(native_width, native_height);
            displays.push(PhysicalDisplayInfo {
                display_id,
                connector_name,
                display_name,
                native_width,
                native_height,
                logical_width,
                logical_height,
                stream_width: native_width,
                stream_height: native_height,
                refresh_hz,
                origin_x,
                origin_y,
                rotation_clockwise_degree: wayland_transform_to_clockwise_deg(out.transform),
                main_display: idx == 0,
                modes,
            });
        }
    } else if !drm_connectors.is_empty() {
        for (idx, (connector_name, raw_modes)) in drm_connectors.into_iter().enumerate() {
            let Some(&(native_width, native_height)) = raw_modes.first() else {
                continue;
            };
            let modes = dedup_and_sort_display_modes(raw_modes.into_iter().map(|(w, h)| {
                PhysicalDisplayMode {
                    width: w,
                    height: h,
                    refresh_hz: 60,
                }
            }));
            let display_id = stable_physical_display_id(&connector_name, &mut used_ids);
            displays.push(PhysicalDisplayInfo {
                display_id,
                connector_name: connector_name.clone(),
                display_name: connector_name,
                native_width,
                native_height,
                logical_width: native_width,
                logical_height: native_height,
                stream_width: native_width,
                stream_height: native_height,
                refresh_hz: 60,
                origin_x: 0,
                origin_y: 0,
                rotation_clockwise_degree: 0,
                main_display: idx == 0,
                modes,
            });
        }
    }

    if displays.is_empty() {
        displays.push(PhysicalDisplayInfo::headless_fallback());
    }
    displays
}
