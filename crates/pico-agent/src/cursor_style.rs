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

mod bitmap_geometry;
mod classifier;
mod tracker;
mod xcursor;

const LOG_TARGET: &str = module_path!();
const MAX_CURSOR_DIM: u32 = 512;

pub use self::bitmap_geometry::{
    CursorBitmapSample, CursorObservation, CursorObserver, CursorPixelFormat,
    classify_cursor_geometry, normalize_cursor_to_premul_rgba,
};
pub use self::classifier::CursorStyleClassifier;
pub use self::tracker::{CursorStyleDeduplicator, MultiDisplayCursorStyleTracker};
pub use self::xcursor::{
    STANDARD_CURSOR_STYLE_MAPPINGS, XCursorImage, parse_xcursor_bytes,
    standard_cursor_name_to_style,
};
