use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use pico_protocol::input::MouseCursorStyle;

use super::MAX_CURSOR_DIM;

const XCUR_MAGIC: &[u8; 4] = b"Xcur";
const XCUR_IMAGE_TYPE: u32 = 0xfffd_0002;
const MAX_ANIM_FRAMES_PER_SIZE: usize = 2;

/// Decoded single image chunk from an XCursor (`"Xcur"`) binary file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XCursorImage {
    pub nominal_size: u32,
    pub width: u32,
    pub height: u32,
    pub xhot: u32,
    pub yhot: u32,
    pub delay_ms: u32,
    /// Premultiplied BGRA bytes (`width * height * 4`).
    pub bgra_premul: Vec<u8>,
}

/// Parse all valid image chunks from a standard XCursor (`"Xcur"`) binary payload.
pub fn parse_xcursor_bytes(data: &[u8]) -> Result<Vec<XCursorImage>, String> {
    if data.len() < 16 {
        return Err("XCursor payload shorter than 16-byte header".to_owned());
    }
    if &data[0..4] != XCUR_MAGIC {
        return Err("invalid XCursor magic (expected 'Xcur')".to_owned());
    }
    let header_size = read_u32_le(data, 4)? as usize;
    let _version = read_u32_le(data, 8)?;
    let ntoc = read_u32_le(data, 12)? as usize;

    if header_size < 16 || header_size > data.len() {
        return Err(format!("invalid XCursor header size: {header_size}"));
    }
    let toc_bytes = ntoc
        .checked_mul(12)
        .ok_or_else(|| "XCursor TOC length overflow".to_owned())?;
    let toc_end = header_size
        .checked_add(toc_bytes)
        .ok_or_else(|| "XCursor TOC end overflow".to_owned())?;
    if toc_end > data.len() {
        return Err("XCursor TOC extends past EOF".to_owned());
    }

    let mut images = Vec::new();
    let mut frames_per_size: HashMap<u32, usize> = HashMap::new();

    for i in 0..ntoc {
        let entry_off = header_size + i * 12;
        let chunk_type = read_u32_le(data, entry_off)?;
        if chunk_type != XCUR_IMAGE_TYPE {
            continue;
        }
        let subtype = read_u32_le(data, entry_off + 4)?;
        let pos = read_u32_le(data, entry_off + 8)? as usize;

        let count_entry = frames_per_size.entry(subtype).or_insert(0);
        if *count_entry >= MAX_ANIM_FRAMES_PER_SIZE {
            continue;
        }

        let Some(img_hdr_end) = pos.checked_add(36) else {
            continue;
        };
        if img_hdr_end > data.len() {
            continue;
        }
        let img_header = read_u32_le(data, pos)?;
        let img_type = read_u32_le(data, pos + 4)?;
        if img_header < 36 || img_type != XCUR_IMAGE_TYPE {
            continue;
        }
        let width = read_u32_le(data, pos + 16)?;
        let height = read_u32_le(data, pos + 20)?;
        let xhot = read_u32_le(data, pos + 24)?;
        let yhot = read_u32_le(data, pos + 28)?;
        let delay_ms = read_u32_le(data, pos + 32)?;

        if width == 0 || height == 0 || width > MAX_CURSOR_DIM || height > MAX_CURSOR_DIM {
            continue;
        }
        let Some(pixel_bytes) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            continue;
        };
        let Some(px_start) = pos.checked_add(img_header as usize) else {
            continue;
        };
        let Some(px_end) = px_start.checked_add(pixel_bytes) else {
            continue;
        };
        if px_end > data.len() {
            continue;
        }

        *count_entry += 1;
        images.push(XCursorImage {
            nominal_size: subtype,
            width,
            height,
            xhot,
            yhot,
            delay_ms,
            bgra_premul: data[px_start..px_end].to_vec(),
        });
    }

    Ok(images)
}

#[inline]
fn read_u32_le(data: &[u8], offset: usize) -> Result<u32, String> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| "offset overflow".to_owned())?;
    let bytes: [u8; 4] = data
        .get(offset..end)
        .ok_or_else(|| "unexpected EOF in XCursor".to_owned())?
        .try_into()
        .map_err(|_| "slice conversion failed".to_owned())?;
    Ok(u32::from_le_bytes(bytes))
}

/// Ordered `(cursor_name, style)` mapping table covering X11 and CSS/Wayland cursor names.
///
/// Ordered from primary canonical names to secondary aliases so symlink-shared files retain
/// the most canonical `MouseCursorStyle` mapping.
pub const STANDARD_CURSOR_STYLE_MAPPINGS: &[(&str, MouseCursorStyle)] = &[
    // 1: Default pointer arrow
    ("default", MouseCursorStyle::Default),
    ("left_ptr", MouseCursorStyle::Default),
    ("arrow", MouseCursorStyle::Default),
    ("top_left_arrow", MouseCursorStyle::Default),
    ("right_ptr", MouseCursorStyle::Default),
    // 2: I-beam text cursor
    ("text", MouseCursorStyle::Text),
    ("xterm", MouseCursorStyle::Text),
    ("ibeam", MouseCursorStyle::Text),
    ("vertical-text", MouseCursorStyle::Text),
    // 3: Crosshair
    ("crosshair", MouseCursorStyle::Crosshair),
    ("cross", MouseCursorStyle::Crosshair),
    ("tcross", MouseCursorStyle::Crosshair),
    ("plus", MouseCursorStyle::Crosshair),
    ("cell", MouseCursorStyle::Crosshair),
    // 4: Pointing hand
    ("pointer", MouseCursorStyle::Hand),
    ("hand2", MouseCursorStyle::Hand),
    ("hand", MouseCursorStyle::Hand),
    ("pointing_hand", MouseCursorStyle::Hand),
    // 5: Horizontal resize (E-W)
    ("ew-resize", MouseCursorStyle::ResizeHorizontal),
    ("col-resize", MouseCursorStyle::ResizeHorizontal),
    ("sb_h_double_arrow", MouseCursorStyle::ResizeHorizontal),
    ("h_double_arrow", MouseCursorStyle::ResizeHorizontal),
    ("size_hor", MouseCursorStyle::ResizeHorizontal),
    ("e-resize", MouseCursorStyle::ResizeHorizontal),
    ("w-resize", MouseCursorStyle::ResizeHorizontal),
    ("split_h", MouseCursorStyle::ResizeHorizontal),
    ("left_side", MouseCursorStyle::ResizeHorizontal),
    ("right_side", MouseCursorStyle::ResizeHorizontal),
    // 6: Vertical resize (N-S)
    ("ns-resize", MouseCursorStyle::ResizeVertical),
    ("row-resize", MouseCursorStyle::ResizeVertical),
    ("sb_v_double_arrow", MouseCursorStyle::ResizeVertical),
    ("v_double_arrow", MouseCursorStyle::ResizeVertical),
    ("size_ver", MouseCursorStyle::ResizeVertical),
    ("n-resize", MouseCursorStyle::ResizeVertical),
    ("s-resize", MouseCursorStyle::ResizeVertical),
    ("split_v", MouseCursorStyle::ResizeVertical),
    ("top_side", MouseCursorStyle::ResizeVertical),
    ("bottom_side", MouseCursorStyle::ResizeVertical),
    // 7: Diagonal resize NW-SE
    ("nwse-resize", MouseCursorStyle::ResizeDiagonalNwse),
    ("bd_double_arrow", MouseCursorStyle::ResizeDiagonalNwse),
    ("size_fdiag", MouseCursorStyle::ResizeDiagonalNwse),
    ("top_left_corner", MouseCursorStyle::ResizeDiagonalNwse),
    ("bottom_right_corner", MouseCursorStyle::ResizeDiagonalNwse),
    ("nw-resize", MouseCursorStyle::ResizeDiagonalNwse),
    ("se-resize", MouseCursorStyle::ResizeDiagonalNwse),
    // 8: Diagonal resize NE-SW
    ("nesw-resize", MouseCursorStyle::ResizeDiagonalNesw),
    ("fd_double_arrow", MouseCursorStyle::ResizeDiagonalNesw),
    ("size_bdiag", MouseCursorStyle::ResizeDiagonalNesw),
    ("top_right_corner", MouseCursorStyle::ResizeDiagonalNesw),
    ("bottom_left_corner", MouseCursorStyle::ResizeDiagonalNesw),
    ("ne-resize", MouseCursorStyle::ResizeDiagonalNesw),
    ("sw-resize", MouseCursorStyle::ResizeDiagonalNesw),
    // 9: Open grab / move hand
    ("grab", MouseCursorStyle::Grab),
    ("openhand", MouseCursorStyle::Grab),
    ("hand1", MouseCursorStyle::Grab),
    ("fleur", MouseCursorStyle::Grab),
    ("move", MouseCursorStyle::Grab),
    ("all-scroll", MouseCursorStyle::Grab),
    // 10: Closed grabbing hand
    ("grabbing", MouseCursorStyle::Grabbing),
    ("closedhand", MouseCursorStyle::Grabbing),
    ("dnd-move", MouseCursorStyle::Grabbing),
    ("dnd-none", MouseCursorStyle::Grabbing),
    // 11: Not allowed / forbidden
    ("not-allowed", MouseCursorStyle::NotAllowed),
    ("no-drop", MouseCursorStyle::NotAllowed),
    ("crossed_circle", MouseCursorStyle::NotAllowed),
    ("forbidden", MouseCursorStyle::NotAllowed),
    ("circle", MouseCursorStyle::NotAllowed),
];

/// Map a standard X11 / CSS / Wayland cursor name to [`MouseCursorStyle`].
pub fn standard_cursor_name_to_style(name: &str) -> Option<MouseCursorStyle> {
    STANDARD_CURSOR_STYLE_MAPPINGS
        .iter()
        .find(|&&(k, _)| k == name)
        .map(|&(_, style)| style)
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    if let Some(stripped) = raw.strip_prefix("~/")
        && let Some(h) = home
    {
        return h.join(stripped);
    }
    if raw == "~"
        && let Some(h) = home
    {
        return h.to_path_buf();
    }
    PathBuf::from(raw)
}

pub(super) fn resolve_xcursor_search_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Ok(path_env) = std::env::var("XCURSOR_PATH")
        && !path_env.trim().is_empty()
    {
        let dirs: Vec<PathBuf> = path_env
            .split(':')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|entry| expand_tilde(entry, home.as_deref()))
            .collect();
        if !dirs.is_empty() {
            return dirs;
        }
    }

    let mut dirs = Vec::new();
    if let Some(h) = home.as_deref() {
        dirs.push(h.join(".local/share/icons"));
        dirs.push(h.join(".icons"));
    }
    dirs.push(PathBuf::from("/usr/share/icons"));
    dirs
}

fn parse_index_theme_inherits(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Inherits=") {
            for item in rest.split([',', ';']) {
                let name = item.trim();
                if !name.is_empty() {
                    out.push(name.to_owned());
                }
            }
        }
    }
    out
}

pub(super) fn resolve_theme_inheritance_chain(
    search_dirs: &[PathBuf],
    start_theme: &str,
) -> Vec<String> {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(start_theme.to_owned());
    if start_theme != "default" {
        queue.push_back("default".to_owned());
    }

    while let Some(theme) = queue.pop_front() {
        if !visited.insert(theme.clone()) {
            continue;
        }
        chain.push(theme.clone());
        for dir in search_dirs {
            let index_path = dir.join(&theme).join("index.theme");
            if let Ok(content) = fs::read_to_string(&index_path) {
                for parent in parse_index_theme_inherits(&content) {
                    if !visited.contains(&parent) {
                        queue.push_back(parent);
                    }
                }
            }
        }
    }

    if visited.insert("Adwaita".to_owned()) {
        chain.push("Adwaita".to_owned());
    }
    chain
}
