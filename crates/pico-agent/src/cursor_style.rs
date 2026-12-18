//! Pure Rust XCursor theme loader, deterministic cursor bitmap classifier, and
//! change-deduplicating `MouseCursorStyleEvent` tracker.
//!
//! Recognizes desktop cursor bitmaps across:
//! - Standard XCursor themes (`XCURSOR_THEME`, `XCURSOR_PATH`, `~/.local/share/icons`,
//!   `~/.icons`, `/usr/share/icons`, following `index.theme` `Inherits=` chains) across all
//!   embedded pixel sizes (1x, 1.5x, 2x HiDPI);
//! - Both Straight Alpha and Premultiplied Alpha, and both BGRA (`ARGB8888` LE) and RGBA
//!   (`ABGR8888` LE) channel layouts;
//! - Scale-invariant canonical tight-bbox alpha+luma signature matching for fractional scaling;
//! - Deterministic geometry fallback (hotspot position + non-transparent bbox aspect/symmetry)
//!   with bounded hash caching for application-drawn custom cursors.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pico_protocol::input::MouseCursorStyle;

const XCUR_MAGIC: &[u8; 4] = b"Xcur";
const XCUR_IMAGE_TYPE: u32 = 0xfffd_0002;
const MAX_CURSOR_DIM: u32 = 512;
const MAX_ANIM_FRAMES_PER_SIZE: usize = 2;
const CANONICAL_GRID: usize = 16;
const MAX_CLASSIFIER_CACHE_ENTRIES: usize = 256;

/// Pixel channel order and alpha premultiplication layout of an observed cursor bitmap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CursorPixelFormat {
    /// `[B, G, R, A]` bytes (32-bit LE ARGB8888), premultiplied alpha.
    BgraPremul,
    /// `[B, G, R, A]` bytes (32-bit LE ARGB8888), straight alpha.
    BgraStraight,
    /// `[R, G, B, A]` bytes (32-bit LE ABGR8888), premultiplied alpha.
    RgbaPremul,
    /// `[R, G, B, A]` bytes (32-bit LE ABGR8888), straight alpha.
    RgbaStraight,
}

/// Captured cursor bitmap + hotspot metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorBitmapSample {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub format: CursorPixelFormat,
    pub pixels: Vec<u8>,
}

/// Cursor observation delivered by desktop capture backends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CursorObservation {
    /// Cursor left captured output or is explicitly hidden.
    Hidden,
    /// Cursor image or hotspot updated.
    Bitmap(CursorBitmapSample),
    /// Cursor hotspot position updated in captured output buffer pixel coordinates (zero pixel copy).
    Position {
        x: i32,
        y: i32,
        output_width: u32,
        output_height: u32,
    },
}

/// Thread-safe callback wrapper (`Clone + Debug`) attached to `DesktopCaptureConfig`.
#[derive(Clone)]
pub struct CursorObserver {
    cb: Arc<dyn Fn(CursorObservation) + Send + Sync>,
}

impl CursorObserver {
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(CursorObservation) + Send + Sync + 'static,
    {
        Self { cb: Arc::new(f) }
    }

    pub fn notify(&self, observation: CursorObservation) {
        (self.cb)(observation);
    }
}

impl fmt::Debug for CursorObserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CursorObserver(..)")
    }
}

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

/// Normalize arbitrary cursor pixel buffer into tightly packed Premultiplied RGBA bytes,
/// zeroing RGB on fully transparent pixels (`alpha == 0`) to ensure deterministic hashing.
pub fn normalize_cursor_to_premul_rgba(sample: &CursorBitmapSample) -> Option<Vec<u8>> {
    let w = sample.width as usize;
    let h = sample.height as usize;
    if w == 0 || h == 0 || sample.width > MAX_CURSOR_DIM || sample.height > MAX_CURSOR_DIM {
        return None;
    }
    let row_bytes = w.checked_mul(4)?;
    let stride = (sample.stride as usize).max(row_bytes);
    let required = h
        .checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(row_bytes)?;
    if sample.pixels.len() < required {
        return None;
    }

    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let src_row = &sample.pixels[y * stride..y * stride + row_bytes];
        let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..w {
            let off = x * 4;
            let (mut r, mut g, mut b, a) = match sample.format {
                CursorPixelFormat::BgraPremul | CursorPixelFormat::BgraStraight => (
                    src_row[off + 2],
                    src_row[off + 1],
                    src_row[off],
                    src_row[off + 3],
                ),
                CursorPixelFormat::RgbaPremul | CursorPixelFormat::RgbaStraight => (
                    src_row[off],
                    src_row[off + 1],
                    src_row[off + 2],
                    src_row[off + 3],
                ),
            };
            if a == 0 {
                r = 0;
                g = 0;
                b = 0;
            } else if matches!(
                sample.format,
                CursorPixelFormat::BgraStraight | CursorPixelFormat::RgbaStraight
            ) {
                let a16 = u16::from(a);
                r = ((u16::from(r) * a16 + 127) / 255) as u8;
                g = ((u16::from(g) * a16 + 127) / 255) as u8;
                b = ((u16::from(b) * a16 + 127) / 255) as u8;
            }
            dst_row[off] = r;
            dst_row[off + 1] = g;
            dst_row[off + 2] = b;
            dst_row[off + 3] = a;
        }
    }
    Some(out)
}

fn fnv1a_64_cursor(width: u32, height: u32, premul_rgba: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in width.to_le_bytes().into_iter().chain(height.to_le_bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for &byte in premul_rgba {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[derive(Clone, Copy, Debug)]
struct AlphaBBox {
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
}

impl AlphaBBox {
    fn width(&self) -> u32 {
        self.max_x - self.min_x + 1
    }

    fn height(&self) -> u32 {
        self.max_y - self.min_y + 1
    }
}

fn compute_alpha_bbox(width: u32, height: u32, premul_rgba: &[u8]) -> Option<AlphaBBox> {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut found = false;

    let w = width as usize;
    for y in 0..(height as usize) {
        for x in 0..w {
            let a = premul_rgba[(y * w + x) * 4 + 3];
            if a >= 8 {
                found = true;
                min_x = min_x.min(x as u32);
                min_y = min_y.min(y as u32);
                max_x = max_x.max(x as u32);
                max_y = max_y.max(y as u32);
            }
        }
    }

    if found {
        Some(AlphaBBox {
            min_x,
            min_y,
            max_x,
            max_y,
        })
    } else {
        None
    }
}

/// Scale-invariant 16x16 canonical signature cropped to the non-transparent bounding box.
#[derive(Clone, Debug)]
struct CanonicalCursorSignature {
    aspect_ratio: f32,
    hot_x_rel: f32,
    hot_y_rel: f32,
    alpha_grid: [u8; CANONICAL_GRID * CANONICAL_GRID],
    luma_grid: [u8; CANONICAL_GRID * CANONICAL_GRID],
}

impl CanonicalCursorSignature {
    fn from_premul_rgba(
        width: u32,
        _height: u32,
        xhot: i32,
        yhot: i32,
        premul_rgba: &[u8],
        bbox: AlphaBBox,
    ) -> Self {
        let bw = bbox.width().max(1);
        let bh = bbox.height().max(1);
        let aspect_ratio = (bw as f32) / (bh as f32);
        let hot_x_rel = (((xhot as f32) - (bbox.min_x as f32)) / (bw as f32)).clamp(0.0, 1.0);
        let hot_y_rel = (((yhot as f32) - (bbox.min_y as f32)) / (bh as f32)).clamp(0.0, 1.0);

        let mut alpha_grid = [0u8; CANONICAL_GRID * CANONICAL_GRID];
        let mut luma_grid = [0u8; CANONICAL_GRID * CANONICAL_GRID];
        let w = width as usize;

        for gy in 0..CANONICAL_GRID {
            let sy = bbox.min_y as usize + (gy * (bh as usize)) / CANONICAL_GRID;
            for gx in 0..CANONICAL_GRID {
                let sx = bbox.min_x as usize + (gx * (bw as usize)) / CANONICAL_GRID;
                let off = (sy * w + sx) * 4;
                let r = u32::from(premul_rgba[off]);
                let g = u32::from(premul_rgba[off + 1]);
                let b = u32::from(premul_rgba[off + 2]);
                let a = premul_rgba[off + 3];
                let idx = gy * CANONICAL_GRID + gx;
                alpha_grid[idx] = a;
                luma_grid[idx] = if a >= 8 {
                    ((r * 77 + g * 150 + b * 29) >> 8) as u8
                } else {
                    0
                };
            }
        }

        Self {
            aspect_ratio,
            hot_x_rel,
            hot_y_rel,
            alpha_grid,
            luma_grid,
        }
    }

    /// Mean per-pixel distance in `[0.0, 1.0]`; lower means closer visual match.
    fn distance(&self, other: &Self) -> f32 {
        let aspect_ratio_ratio = if self.aspect_ratio > other.aspect_ratio {
            self.aspect_ratio / other.aspect_ratio.max(0.05)
        } else {
            other.aspect_ratio / self.aspect_ratio.max(0.05)
        };
        if aspect_ratio_ratio > 1.35 {
            return 1.0;
        }
        let hot_diff =
            (self.hot_x_rel - other.hot_x_rel).abs() + (self.hot_y_rel - other.hot_y_rel).abs();
        if hot_diff > 0.45 {
            return 1.0;
        }

        let mut alpha_diff_sum: u32 = 0;
        let mut luma_diff_sum: u32 = 0;
        for i in 0..(CANONICAL_GRID * CANONICAL_GRID) {
            alpha_diff_sum += u32::from(self.alpha_grid[i].abs_diff(other.alpha_grid[i]));
            luma_diff_sum += u32::from(self.luma_grid[i].abs_diff(other.luma_grid[i]));
        }
        let norm_alpha =
            (alpha_diff_sum as f32) / ((CANONICAL_GRID * CANONICAL_GRID) as f32 * 255.0);
        let norm_luma = (luma_diff_sum as f32) / ((CANONICAL_GRID * CANONICAL_GRID) as f32 * 255.0);
        norm_alpha * 0.65 + norm_luma * 0.25 + hot_diff * 0.10
    }
}

/// Deterministic geometric fallback classifier for custom app-drawn cursors not present in the
/// XCursor theme database.
pub fn classify_cursor_geometry(
    width: u32,
    height: u32,
    xhot: i32,
    yhot: i32,
    premul_rgba: &[u8],
) -> MouseCursorStyle {
    let Some(bbox) = compute_alpha_bbox(width, height, premul_rgba) else {
        return MouseCursorStyle::Unknown;
    };

    let bw = bbox.width().max(1);
    let bh = bbox.height().max(1);
    let aspect = (bw as f32) / (bh as f32);
    let hx_rel = (((xhot as f32) - (bbox.min_x as f32)) / (bw as f32)).clamp(0.0, 1.0);
    let hy_rel = (((yhot as f32) - (bbox.min_y as f32)) / (bh as f32)).clamp(0.0, 1.0);

    // Tall thin vertical shape with centered hotspot -> I-beam text or vertical resize.
    if aspect <= 0.52 && (0.20..=0.80).contains(&hy_rel) {
        // Distinguish I-beam (thin stem near middle) vs vertical double-arrow (wider tips).
        let mid_y = bbox.min_y + bh / 2;
        let mut mid_opaque = 0u32;
        let w = width as usize;
        for x in bbox.min_x..=bbox.max_x {
            if premul_rgba[(mid_y as usize * w + x as usize) * 4 + 3] >= 32 {
                mid_opaque += 1;
            }
        }
        if mid_opaque * 2 <= bw {
            return MouseCursorStyle::Text;
        }
        return MouseCursorStyle::ResizeVertical;
    }

    // Wide flat shape with centered hotspot -> horizontal resize.
    if aspect >= 1.60 && (0.25..=0.75).contains(&hx_rel) {
        return MouseCursorStyle::ResizeHorizontal;
    }

    // Centered hotspot: inspect diagonal vs axial cross symmetry.
    if (0.32..=0.68).contains(&hx_rel) && (0.32..=0.68).contains(&hy_rel) {
        let mut main_diag = 0u32;
        let mut anti_diag = 0u32;
        let mut axis_pixels = 0u32;
        let mut corner_pixels = 0u32;
        let mut total_opaque = 0u32;
        let w = width as usize;
        let cx = (bbox.min_x + bbox.max_x) as f32 * 0.5;
        let cy = (bbox.min_y + bbox.max_y) as f32 * 0.5;
        let tol_x = (bw as f32 * 0.18).max(1.5);
        let tol_y = (bh as f32 * 0.18).max(1.5);

        for y in bbox.min_y..=bbox.max_y {
            let yn = ((y - bbox.min_y) as f32) / (bh.saturating_sub(1).max(1) as f32);
            for x in bbox.min_x..=bbox.max_x {
                if premul_rgba[(y as usize * w + x as usize) * 4 + 3] < 32 {
                    continue;
                }
                total_opaque += 1;
                let xn = ((x - bbox.min_x) as f32) / (bw.saturating_sub(1).max(1) as f32);
                if (xn - yn).abs() <= 0.22 {
                    main_diag += 1;
                }
                if (xn + yn - 1.0).abs() <= 0.22 {
                    anti_diag += 1;
                }
                if ((x as f32) - cx).abs() <= tol_x || ((y as f32) - cy).abs() <= tol_y {
                    axis_pixels += 1;
                } else {
                    corner_pixels += 1;
                }
            }
        }

        if total_opaque > 0 {
            if (axis_pixels as f32) / (total_opaque as f32) >= 0.80
                && corner_pixels * 4 < total_opaque
            {
                return MouseCursorStyle::Crosshair;
            }
            if main_diag > anti_diag.saturating_mul(3) / 2
                && (main_diag as f32) / (total_opaque as f32) >= 0.55
            {
                return MouseCursorStyle::ResizeDiagonalNwse;
            }
            if anti_diag > main_diag.saturating_mul(3) / 2
                && (anti_diag as f32) / (total_opaque as f32) >= 0.55
            {
                return MouseCursorStyle::ResizeDiagonalNesw;
            }
        }
        return MouseCursorStyle::Grab;
    }

    // Top-middle hotspot (index finger tip) -> pointing hand.
    if (0.22..=0.65).contains(&hx_rel) && hy_rel <= 0.25 {
        return MouseCursorStyle::Hand;
    }

    // Top-left hotspot -> default arrow pointer.
    MouseCursorStyle::Default
}

/// Cursor style classifier backed by an XCursor theme database, scale-invariant templates,
/// geometric fallback, and a bounded result cache.
pub struct CursorStyleClassifier {
    exact_hash_map: HashMap<(u64, i32, i32), MouseCursorStyle>,
    /// Pixel-only hash map (ignores slight hotspot rounding differences across compositors).
    pixel_hash_map: HashMap<u64, MouseCursorStyle>,
    canonical_templates: Vec<(CanonicalCursorSignature, MouseCursorStyle)>,
    cache: HashMap<(u64, i32, i32), MouseCursorStyle>,
    cache_order: VecDeque<(u64, i32, i32)>,
}

impl CursorStyleClassifier {
    /// Construct an empty classifier (geometry fallback only).
    pub fn empty() -> Self {
        Self {
            exact_hash_map: HashMap::new(),
            pixel_hash_map: HashMap::new(),
            canonical_templates: Vec::new(),
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
        }
    }

    /// Load the active desktop XCursor theme from environment (`XCURSOR_THEME`, `XCURSOR_PATH`,
    /// `~/.local/share/icons`, `~/.icons`, `/usr/share/icons`) following `index.theme` inheritance.
    pub fn from_system_env() -> Self {
        let mut classifier = Self::empty();
        let search_dirs = resolve_xcursor_search_dirs();
        let start_theme = std::env::var("XCURSOR_THEME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_owned());

        let theme_chain = resolve_theme_inheritance_chain(&search_dirs, &start_theme);
        let mut loaded_files = 0usize;
        let mut loaded_images = 0usize;

        for theme in &theme_chain {
            for dir in &search_dirs {
                let cursors_dir = dir.join(theme).join("cursors");
                if !cursors_dir.is_dir() {
                    continue;
                }
                let (files, imgs) = classifier.load_cursors_dir(&cursors_dir);
                loaded_files += files;
                loaded_images += imgs;
            }
        }

        tracing::info!(
            themes = ?theme_chain,
            loaded_files,
            loaded_images,
            exact_entries = classifier.exact_hash_map.len(),
            "initialized XCursor style classifier"
        );
        classifier
    }

    /// Load standard cursors from a single `.../cursors` directory (useful for tests & custom paths).
    pub fn load_cursors_dir(&mut self, cursors_dir: &Path) -> (usize, usize) {
        let mut files = 0usize;
        let mut images = 0usize;
        for &(name, style) in STANDARD_CURSOR_STYLE_MAPPINGS {
            let path = cursors_dir.join(name);
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(parsed) = parse_xcursor_bytes(&bytes) else {
                continue;
            };
            if parsed.is_empty() {
                continue;
            }
            files += 1;
            for img in parsed {
                self.register_xcursor_image(&img, style);
                images += 1;
            }
        }
        (files, images)
    }

    /// Register a single decoded XCursor image under a known `MouseCursorStyle`.
    pub fn register_xcursor_image(&mut self, img: &XCursorImage, style: MouseCursorStyle) {
        let sample = CursorBitmapSample {
            width: img.width,
            height: img.height,
            stride: img.width.saturating_mul(4),
            hotspot_x: img.xhot as i32,
            hotspot_y: img.yhot as i32,
            format: CursorPixelFormat::BgraPremul,
            pixels: img.bgra_premul.clone(),
        };
        let Some(premul_rgba) = normalize_cursor_to_premul_rgba(&sample) else {
            return;
        };
        let pix_hash = fnv1a_64_cursor(img.width, img.height, &premul_rgba);
        self.exact_hash_map
            .entry((pix_hash, sample.hotspot_x, sample.hotspot_y))
            .or_insert(style);
        self.pixel_hash_map.entry(pix_hash).or_insert(style);

        if let Some(bbox) = compute_alpha_bbox(img.width, img.height, &premul_rgba) {
            let sig = CanonicalCursorSignature::from_premul_rgba(
                img.width,
                img.height,
                sample.hotspot_x,
                sample.hotspot_y,
                &premul_rgba,
                bbox,
            );
            // Keep canonical template list compact (dedup near-identical sizes of same style).
            let duplicate = self
                .canonical_templates
                .iter()
                .any(|(existing, st)| *st == style && existing.distance(&sig) < 0.03);
            if !duplicate {
                self.canonical_templates.push((sig, style));
            }
        }
    }

    pub fn exact_entry_count(&self) -> usize {
        self.exact_hash_map.len()
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    /// Classify a [`CursorObservation`] into a [`MouseCursorStyle`] without mutating any lock or cache
    /// (lock-free shared path for multi-display capture threads).
    pub fn classify_observation_shared(&self, obs: &CursorObservation) -> MouseCursorStyle {
        match obs {
            CursorObservation::Hidden | CursorObservation::Position { .. } => {
                MouseCursorStyle::Unknown
            }
            CursorObservation::Bitmap(sample) => self.classify_bitmap_shared(sample),
        }
    }

    pub fn classify_bitmap_shared(&self, sample: &CursorBitmapSample) -> MouseCursorStyle {
        let Some(premul_rgba) = normalize_cursor_to_premul_rgba(sample) else {
            return MouseCursorStyle::Unknown;
        };
        let pix_hash = fnv1a_64_cursor(sample.width, sample.height, &premul_rgba);
        let key = (pix_hash, sample.hotspot_x, sample.hotspot_y);

        if let Some(&style) = self.exact_hash_map.get(&key) {
            return style;
        }
        if let Some(&style) = self.pixel_hash_map.get(&pix_hash) {
            return style;
        }
        if let Some(&cached) = self.cache.get(&key) {
            return cached;
        }
        self.classify_normalized_miss(sample, &premul_rgba)
    }

    fn classify_normalized_miss(
        &self,
        sample: &CursorBitmapSample,
        premul_rgba: &[u8],
    ) -> MouseCursorStyle {
        let Some(bbox) = compute_alpha_bbox(sample.width, sample.height, premul_rgba) else {
            return MouseCursorStyle::Unknown;
        };

        let mut best_match: Option<(f32, MouseCursorStyle)> = None;
        if !self.canonical_templates.is_empty() {
            let query_sig = CanonicalCursorSignature::from_premul_rgba(
                sample.width,
                sample.height,
                sample.hotspot_x,
                sample.hotspot_y,
                premul_rgba,
                bbox,
            );
            for (tmpl, style) in &self.canonical_templates {
                let dist = query_sig.distance(tmpl);
                if dist < 0.14 && best_match.is_none_or(|(best_d, _)| dist < best_d) {
                    best_match = Some((dist, *style));
                }
            }
        }

        best_match.map(|(_, st)| st).unwrap_or_else(|| {
            classify_cursor_geometry(
                sample.width,
                sample.height,
                sample.hotspot_x,
                sample.hotspot_y,
                premul_rgba,
            )
        })
    }

    /// Classify a [`CursorObservation`] into a [`MouseCursorStyle`].
    pub fn classify_observation(&mut self, obs: &CursorObservation) -> MouseCursorStyle {
        match obs {
            CursorObservation::Hidden | CursorObservation::Position { .. } => {
                MouseCursorStyle::Unknown
            }
            CursorObservation::Bitmap(sample) => self.classify_bitmap(sample),
        }
    }

    /// Classify a single cursor bitmap + hotspot sample using exact hash -> pixel hash ->
    /// bounded cache -> canonical template matching -> deterministic geometric fallback.
    pub fn classify_bitmap(&mut self, sample: &CursorBitmapSample) -> MouseCursorStyle {
        let Some(premul_rgba) = normalize_cursor_to_premul_rgba(sample) else {
            return MouseCursorStyle::Unknown;
        };
        let pix_hash = fnv1a_64_cursor(sample.width, sample.height, &premul_rgba);
        let key = (pix_hash, sample.hotspot_x, sample.hotspot_y);

        if let Some(&style) = self.exact_hash_map.get(&key) {
            return style;
        }
        if let Some(&style) = self.pixel_hash_map.get(&pix_hash) {
            return style;
        }
        if let Some(&cached) = self.cache.get(&key) {
            return cached;
        }

        let resolved = self.classify_normalized_miss(sample, &premul_rgba);
        self.insert_cache(key, resolved);
        resolved
    }

    fn insert_cache(&mut self, key: (u64, i32, i32), style: MouseCursorStyle) {
        if self.cache.contains_key(&key) {
            return;
        }
        if self.cache.len() >= MAX_CLASSIFIER_CACHE_ENTRIES
            && let Some(evicted) = self.cache_order.pop_front()
        {
            self.cache.remove(&evicted);
        }
        self.cache.insert(key, style);
        self.cache_order.push_back(key);
    }
}

/// Deduplicates emitted `MouseCursorStyleEvent` values so updates are only sent on initial
/// desktop session sync and when the classified style actually changes.
#[derive(Clone, Copy, Debug, Default)]
pub struct CursorStyleDeduplicator {
    last_emitted: Option<MouseCursorStyle>,
}

impl CursorStyleDeduplicator {
    pub const fn new() -> Self {
        Self { last_emitted: None }
    }

    pub fn reset(&mut self) {
        self.last_emitted = None;
    }

    pub fn last_emitted(&self) -> Option<MouseCursorStyle> {
        self.last_emitted
    }

    /// Returns `Some(style)` only on the first observation after reset or when `style` changed.
    pub fn observe(&mut self, style: MouseCursorStyle) -> Option<MouseCursorStyle> {
        if self.last_emitted == Some(style) {
            None
        } else {
            self.last_emitted = Some(style);
            Some(style)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisplayCursorState {
    Hidden,
    Visible { style: MouseCursorStyle, seq: u64 },
}

/// Aggregates cursor visibility and style observations across multiple concurrent desktop capture
/// streams keyed by `display_id`.
///
/// Guarantees that a lagging `Hidden` (`MouseCursorStyle::Unknown`) observation from a display the
/// cursor just left never clobbers an active visible cursor style on another display, and emits
/// `MouseCursorStyle::Unknown (0)` only once all tracked displays are hidden (or the sole visible
/// display is removed).
#[derive(Clone, Debug, Default)]
pub struct MultiDisplayCursorStyleTracker {
    displays: HashMap<String, DisplayCursorState>,
    active_display: Option<String>,
    next_seq: u64,
    dedup: CursorStyleDeduplicator,
}

impl MultiDisplayCursorStyleTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.displays.clear();
        self.active_display = None;
        self.next_seq = 0;
        self.dedup.reset();
    }

    pub fn last_emitted(&self) -> Option<MouseCursorStyle> {
        self.dedup.last_emitted()
    }

    pub fn active_display(&self) -> Option<&str> {
        self.active_display.as_deref()
    }

    pub fn tracked_display_count(&self) -> usize {
        self.displays.len()
    }

    /// Record a classified cursor style observation for `display_id`.
    /// Returns `Some(style)` only when the aggregated headset cursor style should be updated.
    pub fn observe(
        &mut self,
        display_id: &str,
        style: MouseCursorStyle,
    ) -> Option<MouseCursorStyle> {
        if style != MouseCursorStyle::Unknown {
            self.next_seq = self.next_seq.wrapping_add(1);
            let key = display_id.to_owned();
            self.displays.insert(
                key.clone(),
                DisplayCursorState::Visible {
                    style,
                    seq: self.next_seq,
                },
            );
            self.active_display = Some(key);
            return self.dedup.observe(style);
        }

        self.displays
            .insert(display_id.to_owned(), DisplayCursorState::Hidden);
        if self.active_display.as_deref() == Some(display_id) {
            self.active_display = None;
        }
        self.reconcile_visible_or_hidden()
    }

    /// Remove a display whose stream stopped or whose virtual output was closed.
    /// Returns `Some(style)` if the headset cursor style must transition (e.g. to another visible
    /// display, or to `Unknown` if the removed display was the only visible cursor holder).
    pub fn remove_display(&mut self, display_id: &str) -> Option<MouseCursorStyle> {
        let removed = self.displays.remove(display_id);
        let was_active = self.active_display.as_deref() == Some(display_id);
        if was_active {
            self.active_display = None;
        }
        if removed.is_none() && !was_active {
            return None;
        }
        if let Some((other_id, other_style)) = self.pick_most_recent_visible() {
            self.active_display = Some(other_id);
            return self.dedup.observe(other_style);
        }
        if matches!(removed, Some(DisplayCursorState::Visible { .. })) || was_active {
            return self.dedup.observe(MouseCursorStyle::Unknown);
        }
        None
    }

    fn pick_most_recent_visible(&self) -> Option<(String, MouseCursorStyle)> {
        if let Some(active_id) = &self.active_display
            && let Some(DisplayCursorState::Visible { style, .. }) = self.displays.get(active_id)
        {
            return Some((active_id.clone(), *style));
        }
        self.displays
            .iter()
            .filter_map(|(id, st)| match *st {
                DisplayCursorState::Visible { style, seq } => Some((seq, id, style)),
                DisplayCursorState::Hidden => None,
            })
            .max_by_key(|(seq, _, _)| *seq)
            .map(|(_, id, style)| (id.clone(), style))
    }

    fn reconcile_visible_or_hidden(&mut self) -> Option<MouseCursorStyle> {
        if let Some((other_id, other_style)) = self.pick_most_recent_visible() {
            self.active_display = Some(other_id);
            self.dedup.observe(other_style)
        } else {
            self.active_display = None;
            self.dedup.observe(MouseCursorStyle::Unknown)
        }
    }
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

fn resolve_xcursor_search_dirs() -> Vec<PathBuf> {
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

fn resolve_theme_inheritance_chain(search_dirs: &[PathBuf], start_theme: &str) -> Vec<String> {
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
