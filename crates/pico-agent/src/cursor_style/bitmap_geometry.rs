use std::fmt;
use std::sync::Arc;

use pico_protocol::input::MouseCursorStyle;

use super::MAX_CURSOR_DIM;

const CANONICAL_GRID: usize = 16;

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

pub(super) fn fnv1a_64_cursor(width: u32, height: u32, premul_rgba: &[u8]) -> u64 {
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
pub(super) struct AlphaBBox {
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

pub(super) fn compute_alpha_bbox(width: u32, height: u32, premul_rgba: &[u8]) -> Option<AlphaBBox> {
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
pub(super) struct CanonicalCursorSignature {
    aspect_ratio: f32,
    hot_x_rel: f32,
    hot_y_rel: f32,
    alpha_grid: [u8; CANONICAL_GRID * CANONICAL_GRID],
    luma_grid: [u8; CANONICAL_GRID * CANONICAL_GRID],
}

impl CanonicalCursorSignature {
    pub(super) fn from_premul_rgba(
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
    pub(super) fn distance(&self, other: &Self) -> f32 {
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
