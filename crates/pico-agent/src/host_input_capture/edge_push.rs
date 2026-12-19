use std::time::{Duration, Instant};

use super::types::{
    DEFAULT_EDGE_PUSH_THRESHOLD_PX, DEFAULT_EDGE_PUSH_WINDOW, DEFAULT_EDGE_REENTRY_COOLDOWN,
    DEFAULT_EDGE_TOLERANCE_PX, DisplayRect, EdgeEntryInfo, HostCursorPosition, OuterScreenEdge,
};

// =============================================================================
// 2. Pure Multi-Monitor Outer-Edge Sustained Push Detector
// =============================================================================

/// Detects intentional outward mouse push against an exterior 2D multi-monitor boundary while
/// completely ignoring internal multi-monitor seams, active button drags, and brief bumps.
#[derive(Clone, Debug)]
pub struct EdgePushDetector {
    displays: Vec<DisplayRect>,
    tolerance_px: i32,
    window: Duration,
    threshold_px: i32,
    cooldown: Duration,
    active_display_id: Option<String>,
    active_edge: Option<OuterScreenEdge>,
    accumulated_px: i32,
    window_start: Option<Instant>,
    cooldown_until: Option<Instant>,
}

impl Default for EdgePushDetector {
    fn default() -> Self {
        Self::new(
            DEFAULT_EDGE_TOLERANCE_PX,
            DEFAULT_EDGE_PUSH_WINDOW,
            DEFAULT_EDGE_PUSH_THRESHOLD_PX,
            DEFAULT_EDGE_REENTRY_COOLDOWN,
        )
    }
}

impl EdgePushDetector {
    pub fn new(tolerance_px: i32, window: Duration, threshold_px: i32, cooldown: Duration) -> Self {
        Self {
            displays: Vec::new(),
            tolerance_px: tolerance_px.max(0),
            window,
            threshold_px: threshold_px.max(1),
            cooldown,
            active_display_id: None,
            active_edge: None,
            accumulated_px: 0,
            window_start: None,
            cooldown_until: None,
        }
    }

    pub fn set_displays(&mut self, displays: Vec<DisplayRect>) {
        self.displays = displays;
    }

    pub fn reset_accumulator(&mut self) {
        self.active_display_id = None;
        self.active_edge = None;
        self.accumulated_px = 0;
        self.window_start = None;
    }

    pub fn arm_cooldown_at(&mut self, now: Instant) {
        self.reset_accumulator();
        if !self.cooldown.is_zero() {
            self.cooldown_until = Some(now + self.cooldown);
        }
    }

    pub fn in_cooldown_at(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| now < until)
    }

    /// Returns `true` if another display adjoins `current` along `edge` at the cursor's
    /// orthogonal coordinate, meaning this edge point is an internal multi-monitor seam.
    pub fn is_internal_seam(
        displays: &[DisplayRect],
        current: &DisplayRect,
        edge: OuterScreenEdge,
        norm_x: f32,
        norm_y: f32,
        seam_tolerance_px: i32,
    ) -> bool {
        if displays.len() <= 1 {
            return false;
        }
        let tol = f64::from(seam_tolerance_px.max(1));
        let cx0 = i64::from(current.x);
        let cy0 = i64::from(current.y);
        let cw = i64::from(current.width.max(1));
        let ch = i64::from(current.height.max(1));
        let cx1 = cx0 + cw;
        let cy1 = cy0 + ch;
        let gx = cx0 as f64 + f64::from(norm_x.clamp(0.0, 1.0)) * (cw as f64);
        let gy = cy0 as f64 + f64::from(norm_y.clamp(0.0, 1.0)) * (ch as f64);

        for other in displays {
            if other.display_id == current.display_id {
                continue;
            }
            let ox0 = i64::from(other.x);
            let oy0 = i64::from(other.y);
            let ox1 = ox0 + i64::from(other.width.max(1));
            let oy1 = oy0 + i64::from(other.height.max(1));

            let adjacent = match edge {
                OuterScreenEdge::Left => {
                    (ox1 - cx0).abs() as f64 <= tol
                        && gy >= (oy0 as f64) - tol
                        && gy <= (oy1 as f64) + tol
                }
                OuterScreenEdge::Right => {
                    (ox0 - cx1).abs() as f64 <= tol
                        && gy >= (oy0 as f64) - tol
                        && gy <= (oy1 as f64) + tol
                }
                OuterScreenEdge::Top => {
                    (oy1 - cy0).abs() as f64 <= tol
                        && gx >= (ox0 as f64) - tol
                        && gx <= (ox1 as f64) + tol
                }
                OuterScreenEdge::Bottom => {
                    (oy0 - cy1).abs() as f64 <= tol
                        && gx >= (ox0 as f64) - tol
                        && gx <= (ox1 as f64) + tol
                }
            };
            if adjacent {
                return true;
            }
        }
        false
    }

    /// Feed a physical mouse relative movement `(dx, dy)` in State A. Returns `Some(EdgeEntryInfo)`
    /// once sustained outward push on a non-seam outer boundary reaches `threshold_px` within
    /// `window` with zero mouse buttons pressed.
    pub fn on_relative_motion(
        &mut self,
        dx: i32,
        dy: i32,
        cursor: Option<&HostCursorPosition>,
        any_button_pressed: bool,
        now: Instant,
    ) -> Option<EdgeEntryInfo> {
        if any_button_pressed || self.in_cooldown_at(now) {
            self.reset_accumulator();
            return None;
        }
        let Some(pos) = cursor else {
            self.reset_accumulator();
            return None;
        };
        if pos.output_width == 0 || pos.output_height == 0 {
            self.reset_accumulator();
            return None;
        }

        let max_x = pos.output_width.saturating_sub(1) as i32;
        let max_y = pos.output_height.saturating_sub(1) as i32;
        let tol = self.tolerance_px;

        // Cursor must sit within the display's bounds (allowing slight compositor rounding up to +tol).
        if pos.x < -tol || pos.x > max_x + tol + 1 || pos.y < -tol || pos.y > max_y + tol + 1 {
            self.reset_accumulator();
            return None;
        }

        let norm_x = (pos.x.clamp(0, max_x) as f32) / (max_x.max(1) as f32);
        let norm_y = (pos.y.clamp(0, max_y) as f32) / (max_y.max(1) as f32);

        let current_rect = self
            .displays
            .iter()
            .find(|d| d.display_id == pos.display_id)
            .cloned();

        let outer_flags = {
            let check = |edge: OuterScreenEdge| -> bool {
                let hugging = match edge {
                    OuterScreenEdge::Left => pos.x <= tol,
                    OuterScreenEdge::Right => pos.x >= max_x - tol,
                    OuterScreenEdge::Top => pos.y <= tol,
                    OuterScreenEdge::Bottom => pos.y >= max_y - tol,
                };
                if !hugging {
                    return false;
                }
                match current_rect.as_ref() {
                    Some(rect) => !Self::is_internal_seam(
                        &self.displays,
                        rect,
                        edge,
                        norm_x,
                        norm_y,
                        tol.max(2),
                    ),
                    None => true,
                }
            };
            [
                check(OuterScreenEdge::Left),
                check(OuterScreenEdge::Right),
                check(OuterScreenEdge::Top),
                check(OuterScreenEdge::Bottom),
            ]
        };
        let is_outer = |edge: OuterScreenEdge| -> bool {
            match edge {
                OuterScreenEdge::Left => outer_flags[0],
                OuterScreenEdge::Right => outer_flags[1],
                OuterScreenEdge::Top => outer_flags[2],
                OuterScreenEdge::Bottom => outer_flags[3],
            }
        };

        // If already tracking an edge and the user pulls inward on that axis, immediately clear.
        if let Some(tracked) = self.active_edge {
            let pulled_inward = match tracked {
                OuterScreenEdge::Left => dx > 0,
                OuterScreenEdge::Right => dx < 0,
                OuterScreenEdge::Top => dy > 0,
                OuterScreenEdge::Bottom => dy < 0,
            };
            if pulled_inward || !is_outer(tracked) {
                self.reset_accumulator();
            }
        }

        // Select the outer edge receiving the largest positive outward push in this motion step.
        let mut best: Option<(OuterScreenEdge, i32)> = None;
        for edge in OuterScreenEdge::ALL {
            if !is_outer(edge) {
                continue;
            }
            let outward = match edge {
                OuterScreenEdge::Left => -dx,
                OuterScreenEdge::Right => dx,
                OuterScreenEdge::Top => -dy,
                OuterScreenEdge::Bottom => dy,
            };
            if outward > 0 && best.is_none_or(|(_, best_push)| outward > best_push) {
                best = Some((edge, outward));
            }
        }

        let (edge, push_px) = best?;

        let window_expired = self
            .window_start
            .is_none_or(|start| now.saturating_duration_since(start) > self.window);
        let display_changed = self.active_display_id.as_deref() != Some(pos.display_id.as_str());
        if self.active_edge != Some(edge) || display_changed || window_expired {
            self.active_display_id = Some(pos.display_id.clone());
            self.active_edge = Some(edge);
            self.window_start = Some(now);
            self.accumulated_px = push_px;
        } else {
            self.accumulated_px = self.accumulated_px.saturating_add(push_px);
        }

        if self.accumulated_px >= self.threshold_px {
            self.reset_accumulator();
            let (entry_x, entry_y) = match edge {
                OuterScreenEdge::Left => (0.0, norm_y),
                OuterScreenEdge::Right => (1.0, norm_y),
                OuterScreenEdge::Top => (norm_x, 0.0),
                OuterScreenEdge::Bottom => (norm_x, 1.0),
            };
            return Some(EdgeEntryInfo {
                display_id: pos.display_id.clone(),
                norm_x: entry_x,
                norm_y: entry_y,
                edge,
            });
        }
        None
    }
}
