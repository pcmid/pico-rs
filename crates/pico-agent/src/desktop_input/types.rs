use std::collections::BTreeSet;

use pico_protocol::input::evdev::{
    KEY_CAPSLOCK, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_NUMLOCK,
    KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_RIGHTMETA, KEY_RIGHTSHIFT,
};

use crate::capabilities::PhysicalDisplayInfo;

pub(super) const VIRTUAL_ABS_EXTENT: u32 = 65_535;
pub(super) const SCROLL_PIXELS_PER_DETENT: f64 = 15.0;

/// Selected input injection tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopInputTier {
    WaylandVirtualInput,
    PortalRemoteDesktopEis,
    PortalRemoteDesktopDbus,
    Uinput,
    Custom,
}

/// Logical geometry of a desktop display used for multi-monitor coordinate mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayTargetGeometry {
    pub display_id: String,
    pub connector_name: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
}

impl From<&PhysicalDisplayInfo> for DisplayTargetGeometry {
    fn from(info: &PhysicalDisplayInfo) -> Self {
        Self {
            display_id: info.display_id.clone(),
            connector_name: info.connector_name.clone(),
            origin_x: info.origin_x,
            origin_y: info.origin_y,
            width: info.effective_logical_width(),
            height: info.effective_logical_height(),
        }
    }
}

/// Command sent from `DaemonCore` to the dedicated input worker thread.
#[derive(Clone, Debug, PartialEq)]
pub enum DesktopInputCommand {
    MotionAbsolute {
        display_id: String,
        norm_x: f32,
        norm_y: f32,
    },
    MotionRelative {
        dx: f32,
        dy: f32,
    },
    PointerButton {
        evdev_button: u32,
        pressed: bool,
    },
    PointerScroll {
        /// Horizontal scroll in logical wheel detents (`1.0` = 1 detent, positive = right).
        dx: f32,
        /// Vertical scroll in logical wheel detents (`1.0` = 1 detent, positive = scroll UP).
        dy: f32,
    },
    Key {
        evdev_key: u16,
        pressed: bool,
    },
    UpdateDisplays(Vec<DisplayTargetGeometry>),
    ReleaseAll,
    Shutdown,
}

/// Backend trait implemented by Tier 1/2/3 and test doubles.
///
/// Backends are always owned and driven exclusively on a single thread (either directly or on
/// the dedicated `pico-desktop-input` worker thread), so they do not require `Send`.
pub trait DesktopInputBackend {
    fn tier(&self) -> DesktopInputTier;
    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]);
    fn motion_absolute(&mut self, display_id: &str, norm_x: f32, norm_y: f32)
    -> Result<(), String>;
    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String>;
    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String>;
    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String>;
    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String>;
    fn release_all(&mut self) -> Result<(), String>;
}

// =============================================================================
// Pure coordinate & pressed-key/modifier state helpers
// =============================================================================

/// Clamp a normalized coordinate to `[0.0, 1.0]`, replacing NaN/Inf with `0.0`.
#[inline]
pub fn clamp_norm_coord(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Convert a `MotionEvent` `MOTION_ACTION_SCROLL` `axis_value` into logical wheel detents.
///
/// Per Android `MotionEvent` specification (`AXIS_VSCROLL` / `AXIS_HSCROLL`), scroll axis values
/// are already expressed directly in logical wheel detents (`1.0` = 1 detent). (`InputDeviceEvent`
/// wheel frames with `keycode = 0` or `keycode = 101` use `PICO_WHEEL_UNITS_PER_DETENT = 20.0` /
/// official scroll curves and are scaled separately in `handle_input_device_event`.)
#[inline]
pub fn normalize_motion_scroll_detents(axis_value: i32) -> f32 {
    axis_value as f32
}

/// Accumulates fractional scroll deltas per axis so repeated small steps (e.g. two `0.5` detents)
/// emit whole discrete steps instead of rounding away to zero. Direction reversals or `reset()`
/// clear stale opposite-sign remainders immediately.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ScrollDetentAccumulator {
    rem_x: f64,
    rem_y: f64,
}

impl ScrollDetentAccumulator {
    pub(super) fn reset(&mut self) {
        self.rem_x = 0.0;
        self.rem_y = 0.0;
    }

    fn accumulate_axis(rem: &mut f64, delta: f64) -> i32 {
        if !delta.is_finite() || delta.abs() <= f64::EPSILON {
            return 0;
        }
        if (*rem > 0.0 && delta < 0.0) || (*rem < 0.0 && delta > 0.0) {
            *rem = 0.0;
        }
        let total = *rem + delta;
        let whole = total.trunc();
        *rem = total - whole;
        whole.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    }

    pub(super) fn take_steps(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        (
            Self::accumulate_axis(&mut self.rem_x, dx),
            Self::accumulate_axis(&mut self.rem_y, dy),
        )
    }
}

/// Map normalized `[0.0, 1.0]` coordinate into `[0, extent]`.
#[inline]
pub fn map_norm_to_u32_extent(norm: f32, extent: u32) -> u32 {
    let clamped = f64::from(clamp_norm_coord(norm));
    let max_val = extent.max(1);
    ((clamped * f64::from(max_val)).round() as u32).min(max_val)
}

/// Map a display-local normalized coordinate `(norm_x, norm_y)` into global desktop bounding-box
/// normalized coordinates `(global_x, global_y)` in `[0.0, 1.0]^2`.
pub fn map_display_norm_to_bounding_box(
    displays: &[DisplayTargetGeometry],
    display_id: &str,
    norm_x: f32,
    norm_y: f32,
) -> (f64, f64) {
    let nx = f64::from(clamp_norm_coord(norm_x));
    let ny = f64::from(clamp_norm_coord(norm_y));
    if displays.is_empty() {
        return (nx, ny);
    }

    let target = displays
        .iter()
        .find(|d| d.display_id == display_id)
        .or_else(|| displays.iter().find(|d| d.connector_name == display_id))
        .unwrap_or(&displays[0]);

    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    for d in displays {
        let x0 = i64::from(d.origin_x);
        let y0 = i64::from(d.origin_y);
        let x1 = x0.saturating_add(i64::from(d.width.max(1)));
        let y1 = y0.saturating_add(i64::from(d.height.max(1)));
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    }

    let total_w = (max_x - min_x).max(1) as f64;
    let total_h = (max_y - min_y).max(1) as f64;
    let abs_x = (i64::from(target.origin_x) as f64) + nx * f64::from(target.width.max(1));
    let abs_y = (i64::from(target.origin_y) as f64) + ny * f64::from(target.height.max(1));

    let gx = ((abs_x - min_x as f64) / total_w).clamp(0.0, 1.0);
    let gy = ((abs_y - min_y as f64) / total_h).clamp(0.0, 1.0);
    (gx, gy)
}

/// XKB modifier masks aligned with our standard US evdev keymap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XkbModifierState {
    pub depressed: u32,
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

pub const XKB_MOD_SHIFT: u32 = 1 << 0;
pub const XKB_MOD_LOCK: u32 = 1 << 1;
pub const XKB_MOD_CONTROL: u32 = 1 << 2;
pub const XKB_MOD_MOD1: u32 = 1 << 3; // Alt
pub const XKB_MOD_MOD2: u32 = 1 << 4; // NumLock
pub const XKB_MOD_MOD4: u32 = 1 << 6; // Super / Meta

/// Tracks currently pressed buttons and keys for modifier state and anti-stuck-key cleanup.
#[derive(Clone, Debug, Default)]
pub struct PressedInputState {
    pressed_buttons: BTreeSet<u32>,
    pressed_keys: BTreeSet<u16>,
    caps_lock_locked: bool,
    num_lock_locked: bool,
}

impl PressedInputState {
    pub fn record_button(&mut self, evdev_button: u32, pressed: bool) {
        if pressed {
            self.pressed_buttons.insert(evdev_button);
        } else {
            self.pressed_buttons.remove(&evdev_button);
        }
    }

    pub fn is_button_pressed(&self, evdev_button: u32) -> bool {
        self.pressed_buttons.contains(&evdev_button)
    }

    pub fn record_key(&mut self, evdev_key: u16, pressed: bool) -> XkbModifierState {
        let was_pressed = self.pressed_keys.contains(&evdev_key);
        if pressed {
            self.pressed_keys.insert(evdev_key);
            if !was_pressed {
                match evdev_key {
                    KEY_CAPSLOCK => self.caps_lock_locked = !self.caps_lock_locked,
                    KEY_NUMLOCK => self.num_lock_locked = !self.num_lock_locked,
                    _ => {}
                }
            }
        } else {
            self.pressed_keys.remove(&evdev_key);
        }
        self.modifier_state()
    }

    pub fn modifier_state(&self) -> XkbModifierState {
        let mut depressed = 0u32;
        if self.pressed_keys.contains(&KEY_LEFTSHIFT) || self.pressed_keys.contains(&KEY_RIGHTSHIFT)
        {
            depressed |= XKB_MOD_SHIFT;
        }
        if self.pressed_keys.contains(&KEY_LEFTCTRL) || self.pressed_keys.contains(&KEY_RIGHTCTRL) {
            depressed |= XKB_MOD_CONTROL;
        }
        if self.pressed_keys.contains(&KEY_LEFTALT) || self.pressed_keys.contains(&KEY_RIGHTALT) {
            depressed |= XKB_MOD_MOD1;
        }
        if self.pressed_keys.contains(&KEY_LEFTMETA) || self.pressed_keys.contains(&KEY_RIGHTMETA) {
            depressed |= XKB_MOD_MOD4;
        }

        let mut locked = 0u32;
        if self.caps_lock_locked {
            locked |= XKB_MOD_LOCK;
        }
        if self.num_lock_locked {
            locked |= XKB_MOD_MOD2;
        }

        XkbModifierState {
            depressed,
            latched: 0,
            locked,
            group: 0,
        }
    }

    pub fn take_all_pressed(&mut self) -> (Vec<u32>, Vec<u16>) {
        let buttons: Vec<u32> = std::mem::take(&mut self.pressed_buttons)
            .into_iter()
            .collect();
        let keys: Vec<u16> = std::mem::take(&mut self.pressed_keys).into_iter().collect();
        (buttons, keys)
    }

    pub fn has_any_pressed(&self) -> bool {
        !self.pressed_buttons.is_empty() || !self.pressed_keys.is_empty()
    }
}
