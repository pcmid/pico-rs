use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::Path;

use pico_protocol::input::MouseCursorStyle;

use super::bitmap_geometry::{
    CanonicalCursorSignature, CursorBitmapSample, CursorObservation, CursorPixelFormat,
    classify_cursor_geometry, compute_alpha_bbox, fnv1a_64_cursor, normalize_cursor_to_premul_rgba,
};
use super::xcursor::{
    STANDARD_CURSOR_STYLE_MAPPINGS, XCursorImage, parse_xcursor_bytes,
    resolve_theme_inheritance_chain, resolve_xcursor_search_dirs,
};

const MAX_CLASSIFIER_CACHE_ENTRIES: usize = 256;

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
            target: super::LOG_TARGET,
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
