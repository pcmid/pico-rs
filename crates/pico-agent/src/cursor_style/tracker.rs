use std::collections::HashMap;

use pico_protocol::input::MouseCursorStyle;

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
