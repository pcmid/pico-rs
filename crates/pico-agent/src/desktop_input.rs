//! Cross-compositor unprivileged desktop input injection (`DesktopInputInjector`).
//!
//! Tiered automatic backend selection without root privileges or compositor-name hardcoding:
//! - **Tier 1**: Native Wayland virtual input (`zwlr_virtual_pointer_manager_v1` +
//!   `zwp_virtual_keyboard_manager_v1`), binding per-output v2 virtual pointers when available
//!   and uploading a full standard US evdev XKB keymap via `memfd_create`.
//! - **Tier 2**: XDG `RemoteDesktop` Portal (`zbus`) + pure Rust `libei`/EIS (`reis::ei`) via
//!   `ConnectToEIS`, automatically falling back to Portal DBus `Notify*` methods when
//!   `ConnectToEIS` is unsupported.
//! - **Tier 3**: Linux `/dev/uinput` virtual HID fallback via direct `libc::ioctl` calls
//!   (zero additional crates), mapping target display normalized coordinates into the
//!   multi-monitor bounding box.
//!
//! All injection work runs on a dedicated non-blocking OS worker thread fed by a bounded
//! channel so `DaemonCore`'s TCP control loop is never blocked. Pressed buttons and keys
//! are tracked and automatically released on stream stop, disconnect, toggle-off, or drop.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pico_protocol::input::evdev::{
    BTN_LEFT, KEY_CAPSLOCK, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_NUMLOCK,
    KEY_RIGHTALT, KEY_RIGHTCTRL, KEY_RIGHTMETA, KEY_RIGHTSHIFT,
};
use pico_protocol::input::{
    MOTION_AXIS_HSCROLL, PICO_WHEEL_UNITS_PER_DETENT, SCROLL_VALUE120_PER_DETENT,
    input_device_key_to_evdev, pico_mouse_button_to_evdev,
};
use pico_protocol::messages::{
    InputDeviceEvent, InputDeviceType, MOTION_ACTION_BUTTON_PRESS, MOTION_ACTION_BUTTON_RELEASE,
    MOTION_ACTION_CANCEL, MOTION_ACTION_DOWN, MOTION_ACTION_HOVER_ENTER, MOTION_ACTION_HOVER_EXIT,
    MOTION_ACTION_HOVER_MOVE, MOTION_ACTION_MOVE, MOTION_ACTION_SCROLL, MOTION_ACTION_UP,
    MOUSE_MOVE_KEYCODE, MOUSE_WHEEL_KEYCODE, MotionEvent, XR_SHELL_SOURCE_DISPLAY_REGION,
    XrShellInputButtonEvent,
};
use reis::ei;
use reis::event::{
    Connection as EiConnection, Device as EiDevice, DeviceCapability, EiEvent, EiEventConverter,
};
use reis::handshake::ei_handshake_blocking;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};
use zbus::zvariant::{
    ObjectPath, OwnedFd as ZbusOwnedFd, OwnedObjectPath, OwnedValue, Structure, Value,
};

use crate::capabilities::PhysicalDisplayInfo;
use crate::desktop_capture::portal_request_path_for_sender;

const VIRTUAL_ABS_EXTENT: u32 = 65_535;
const SCROLL_PIXELS_PER_DETENT: f64 = 15.0;
const PORTAL_RD_NON_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(10);
const PORTAL_RD_START_TIMEOUT: Duration = Duration::from_secs(60);
const PORTAL_SCREENCAST_SOURCE_MONITOR: u32 = 1;
const PORTAL_AXIS_VERTICAL: u32 = 0;
const PORTAL_AXIS_HORIZONTAL: u32 = 1;
/// Commands that initiate presses or pointer motion older than this threshold (e.g. queued while
/// blocked waiting on an interactive Portal authorization prompt) are discarded so stale clicks
/// or key presses never fire seconds later; releases, `ReleaseAll`, display updates, and shutdown
/// are always preserved.
const DEFAULT_STALE_INPUT_AGE: Duration = Duration::from_secs(3);

static PORTAL_RD_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_portal_rd_token_id() -> u64 {
    PORTAL_RD_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed)
}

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
/// wheel frames with `keycode = 101` use captured `PICO_WHEEL_UNITS_PER_DETENT = 100.0` per detent
/// and are scaled separately in `handle_input_device_event`.)
#[inline]
pub fn normalize_motion_scroll_detents(axis_value: i32) -> f32 {
    axis_value as f32
}

/// Accumulates fractional scroll deltas per axis so repeated small steps (e.g. two `0.5` detents)
/// emit whole discrete steps instead of rounding away to zero. Direction reversals or `reset()`
/// clear stale opposite-sign remainders immediately.
#[derive(Clone, Copy, Debug, Default)]
struct ScrollDetentAccumulator {
    rem_x: f64,
    rem_y: f64,
}

impl ScrollDetentAccumulator {
    fn reset(&mut self) {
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

    fn take_steps(&mut self, dx: f64, dy: f64) -> (i32, i32) {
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

// =============================================================================
// Standard US evdev XKB v1 keymap generator (cleanroom, zero external deps)
// =============================================================================

/// Build a complete standard XKB v1 keymap for Linux evdev keycodes (XKB code = evdev + 8).
pub fn standard_us_evdev_xkb_keymap() -> &'static str {
    // Every keycode below is `evdev + 8`. Standard US QWERTY + Function + Nav + Keypad + Modifiers.
    r#"xkb_keymap {
xkb_keycodes "evdev_pico_us" {
    minimum = 8;
    maximum = 255;
    <ESC>  = 9;
    <AE01> = 10; <AE02> = 11; <AE03> = 12; <AE04> = 13; <AE05> = 14;
    <AE06> = 15; <AE07> = 16; <AE08> = 17; <AE09> = 18; <AE10> = 19;
    <AE11> = 20; <AE12> = 21; <BKSP> = 22;
    <TAB>  = 23;
    <AD01> = 24; <AD02> = 25; <AD03> = 26; <AD04> = 27; <AD05> = 28;
    <AD06> = 29; <AD07> = 30; <AD08> = 31; <AD09> = 32; <AD10> = 33;
    <AD11> = 34; <AD12> = 35; <RTRN> = 36;
    <LCTL> = 37;
    <AC01> = 38; <AC02> = 39; <AC03> = 40; <AC04> = 41; <AC05> = 42;
    <AC06> = 43; <AC07> = 44; <AC08> = 45; <AC09> = 46; <AC10> = 47;
    <AC11> = 48; <TLDE> = 49;
    <LFSH> = 50; <BKSL> = 51;
    <AB01> = 52; <AB02> = 53; <AB03> = 54; <AB04> = 55; <AB05> = 56;
    <AB06> = 57; <AB07> = 58; <AB08> = 59; <AB09> = 60; <AB10> = 61;
    <RTSH> = 62; <KPMU> = 63; <LALT> = 64; <SPCE> = 65; <CAPS> = 66;
    <FK01> = 67; <FK02> = 68; <FK03> = 69; <FK04> = 70; <FK05> = 71;
    <FK06> = 72; <FK07> = 73; <FK08> = 74; <FK09> = 75; <FK10> = 76;
    <NMLK> = 77; <SCLK> = 78;
    <KP7>  = 79; <KP8>  = 80; <KP9>  = 81; <KPSU> = 82;
    <KP4>  = 83; <KP5>  = 84; <KP6>  = 85; <KPAD> = 86;
    <KP1>  = 87; <KP2>  = 88; <KP3>  = 89; <KP0>  = 90; <KPDL> = 91;
    <FK11> = 95; <FK12> = 96;
    <KPEN> = 104; <RCTL> = 105; <KPDV> = 106; <PRSC> = 107; <RALT> = 108;
    <HOME> = 110; <UP>   = 111; <PGUP> = 112; <LEFT> = 113; <RGHT> = 114;
    <END>  = 115; <DOWN> = 116; <PGDN> = 117; <INS>  = 118; <DELE> = 119;
    <PAUS> = 127;
    <LWIN> = 133; <RWIN> = 134; <MENU> = 135;
};

xkb_types "basic_pico" {
    virtual_modifiers NumLock;

    type "ONE_LEVEL" {
        modifiers = none;
        level_name[Level1] = "Any";
    };
    type "TWO_LEVEL" {
        modifiers = Shift;
        map[Shift] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Shift";
    };
    type "ALPHABETIC" {
        modifiers = Shift + Lock;
        map[Shift] = Level2;
        map[Lock] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Caps";
    };
    type "KEYPAD" {
        modifiers = Shift + NumLock;
        map[Shift] = Level2;
        map[NumLock] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Number";
    };
};

xkb_compatibility "basic_pico" {
    virtual_modifiers NumLock;

    interpret Shift_L+AnyOf(all) { action = SetMods(modifiers=Shift, clearLocks); };
    interpret Shift_R+AnyOf(all) { action = SetMods(modifiers=Shift, clearLocks); };
    interpret Control_L+AnyOf(all) { action = SetMods(modifiers=Control, clearLocks); };
    interpret Control_R+AnyOf(all) { action = SetMods(modifiers=Control, clearLocks); };
    interpret Alt_L+AnyOf(all) { action = SetMods(modifiers=Mod1, clearLocks); };
    interpret Alt_R+AnyOf(all) { action = SetMods(modifiers=Mod1, clearLocks); };
    interpret Super_L+AnyOf(all) { action = SetMods(modifiers=Mod4, clearLocks); };
    interpret Super_R+AnyOf(all) { action = SetMods(modifiers=Mod4, clearLocks); };
    interpret Caps_Lock+AnyOfOrNone(all) { action = LockMods(modifiers=Lock); };
    interpret Num_Lock+AnyOfOrNone(all) { virtualModifier = NumLock; action = LockMods(modifiers=Mod2); };
    interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods, clearLocks); };
};

xkb_symbols "us_pico" {
    name[group1] = "English (US)";

    key <ESC>  { [ Escape ] };
    key <AE01> { [ 1, exclam ] };
    key <AE02> { [ 2, at ] };
    key <AE03> { [ 3, numbersign ] };
    key <AE04> { [ 4, dollar ] };
    key <AE05> { [ 5, percent ] };
    key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] };
    key <AE08> { [ 8, asterisk ] };
    key <AE09> { [ 9, parenleft ] };
    key <AE10> { [ 0, parenright ] };
    key <AE11> { [ minus, underscore ] };
    key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] };
    key <TAB>  { [ Tab, ISO_Left_Tab ] };

    key <AD01> { [ q, Q ] };
    key <AD02> { [ w, W ] };
    key <AD03> { [ e, E ] };
    key <AD04> { [ r, R ] };
    key <AD05> { [ t, T ] };
    key <AD06> { [ y, Y ] };
    key <AD07> { [ u, U ] };
    key <AD08> { [ i, I ] };
    key <AD09> { [ o, O ] };
    key <AD10> { [ p, P ] };
    key <AD11> { [ bracketleft, braceleft ] };
    key <AD12> { [ bracketright, braceright ] };
    key <RTRN> { [ Return ] };

    key <AC01> { [ a, A ] };
    key <AC02> { [ s, S ] };
    key <AC03> { [ d, D ] };
    key <AC04> { [ f, F ] };
    key <AC05> { [ g, G ] };
    key <AC06> { [ h, H ] };
    key <AC07> { [ j, J ] };
    key <AC08> { [ k, K ] };
    key <AC09> { [ l, L ] };
    key <AC10> { [ semicolon, colon ] };
    key <AC11> { [ apostrophe, quotedbl ] };
    key <TLDE> { [ grave, asciitilde ] };
    key <BKSL> { [ backslash, bar ] };

    key <AB01> { [ z, Z ] };
    key <AB02> { [ x, X ] };
    key <AB03> { [ c, C ] };
    key <AB04> { [ v, V ] };
    key <AB05> { [ b, B ] };
    key <AB06> { [ n, N ] };
    key <AB07> { [ m, M ] };
    key <AB08> { [ comma, less ] };
    key <AB09> { [ period, greater ] };
    key <AB10> { [ slash, question ] };
    key <SPCE> { [ space ] };

    key <CAPS> { [ Caps_Lock ] };
    key <LFSH> { [ Shift_L ] };
    key <RTSH> { [ Shift_R ] };
    key <LCTL> { [ Control_L ] };
    key <RCTL> { [ Control_R ] };
    key <LALT> { [ Alt_L ] };
    key <RALT> { [ Alt_R ] };
    key <LWIN> { [ Super_L ] };
    key <RWIN> { [ Super_R ] };
    key <MENU> { [ Menu ] };

    key <FK01> { [ F1 ] };
    key <FK02> { [ F2 ] };
    key <FK03> { [ F3 ] };
    key <FK04> { [ F4 ] };
    key <FK05> { [ F5 ] };
    key <FK06> { [ F6 ] };
    key <FK07> { [ F7 ] };
    key <FK08> { [ F8 ] };
    key <FK09> { [ F9 ] };
    key <FK10> { [ F10 ] };
    key <FK11> { [ F11 ] };
    key <FK12> { [ F12 ] };

    key <PRSC> { [ Print ] };
    key <SCLK> { [ Scroll_Lock ] };
    key <PAUS> { [ Pause ] };
    key <INS>  { [ Insert ] };
    key <DELE> { [ Delete ] };
    key <HOME> { [ Home ] };
    key <END>  { [ End ] };
    key <PGUP> { [ Prior ] };
    key <PGDN> { [ Next ] };
    key <UP>   { [ Up ] };
    key <DOWN> { [ Down ] };
    key <LEFT> { [ Left ] };
    key <RGHT> { [ Right ] };

    key <NMLK> { [ Num_Lock ] };
    key <KPDV> { [ KP_Divide ] };
    key <KPMU> { [ KP_Multiply ] };
    key <KPSU> { [ KP_Subtract ] };
    key <KPAD> { [ KP_Add ] };
    key <KPEN> { [ KP_Enter ] };
    key <KP0>  { [ KP_Insert, KP_0 ] };
    key <KP1>  { [ KP_End, KP_1 ] };
    key <KP2>  { [ KP_Down, KP_2 ] };
    key <KP3>  { [ KP_Next, KP_3 ] };
    key <KP4>  { [ KP_Left, KP_4 ] };
    key <KP5>  { [ KP_Begin, KP_5 ] };
    key <KP6>  { [ KP_Right, KP_6 ] };
    key <KP7>  { [ KP_Home, KP_7 ] };
    key <KP8>  { [ KP_Up, KP_8 ] };
    key <KP9>  { [ KP_Prior, KP_9 ] };
    key <KPDL> { [ KP_Delete, KP_Decimal ] };

    modifier_map Shift   { <LFSH>, <RTSH> };
    modifier_map Lock    { <CAPS> };
    modifier_map Control { <LCTL>, <RCTL> };
    modifier_map Mod1    { <LALT>, <RALT> };
    modifier_map Mod2    { <NMLK> };
    modifier_map Mod4    { <LWIN>, <RWIN> };
};
};
"#
}

fn create_memfd_with_keymap(keymap: &str) -> Result<(OwnedFd, u32), String> {
    // SAFETY: `c"pico-vkbd-keymap"` is a valid NUL-terminated static C string and `MFD_CLOEXEC`
    // is a standard Linux `memfd_create` flag.
    let raw_fd = unsafe { libc::memfd_create(c"pico-vkbd-keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if raw_fd < 0 {
        return Err(format!(
            "memfd_create for virtual keyboard keymap failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `raw_fd >= 0` is a freshly created valid memfd owned exclusively here.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut file = File::from(owned_fd);
    let mut bytes = keymap.as_bytes().to_vec();
    bytes.push(0); // Wayland XkbV1 keymap expects NUL-terminated buffer
    file.write_all(&bytes)
        .map_err(|e| format!("failed to write XKB keymap to memfd: {e}"))?;
    // SAFETY: `file.as_raw_fd()` is an open valid file descriptor owned by `file`.
    let seek_rc = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_SET) };
    if seek_rc < 0 {
        return Err(format!(
            "lseek(0) on keymap memfd failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let size = u32::try_from(bytes.len()).map_err(|_| "keymap size overflows u32".to_owned())?;
    Ok((OwnedFd::from(file), size))
}

// =============================================================================
// Tier 1: Native Wayland virtual pointer (wlr v1/v2) + virtual keyboard (misc v1)
// =============================================================================

#[derive(Clone, Debug)]
struct WaylandOutputTrack {
    output: wl_output::WlOutput,
    xdg_output: Option<zxdg_output_v1::ZxdgOutputV1>,
    name: Option<String>,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
}

struct WaylandVirtualInputState {
    seat: Option<wl_seat::WlSeat>,
    xdg_output_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    pointer_mgr: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    pointer_mgr_version: u32,
    keyboard_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    outputs: BTreeMap<u32, WaylandOutputTrack>,
}

impl WaylandVirtualInputState {
    fn new() -> Self {
        Self {
            seat: None,
            xdg_output_mgr: None,
            pointer_mgr: None,
            pointer_mgr_version: 0,
            keyboard_mgr: None,
            outputs: BTreeMap::new(),
        }
    }

    fn effective_displays(&self) -> Vec<DisplayTargetGeometry> {
        let mut used_ids = BTreeSet::new();
        self.outputs
            .iter()
            .enumerate()
            .map(|(idx, (_, out))| {
                let cname = out
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("wl_output_{idx}"));
                let display_id =
                    crate::capabilities::stable_physical_display_id(&cname, &mut used_ids);
                DisplayTargetGeometry {
                    display_id,
                    connector_name: cname,
                    origin_x: out.origin_x,
                    origin_y: out.origin_y,
                    width: out.width.max(1),
                    height: out.height.max(1),
                }
            })
            .collect()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandVirtualInputState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(5), qh, ());
                    state.seat = Some(seat);
                }
                "wl_output" => {
                    let output =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, name);
                    let xdg_output = state
                        .xdg_output_mgr
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&output, qh, name));
                    state.outputs.insert(
                        name,
                        WaylandOutputTrack {
                            output,
                            xdg_output,
                            name: None,
                            origin_x: 0,
                            origin_y: 0,
                            width: 1920,
                            height: 1080,
                        },
                    );
                }
                "zxdg_output_manager_v1" if state.xdg_output_mgr.is_none() => {
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    state.xdg_output_mgr = Some(mgr);
                }
                "zwlr_virtual_pointer_manager_v1" if state.pointer_mgr.is_none() => {
                    let bind_ver = version.clamp(1, 2);
                    let mgr = registry
                        .bind::<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, _, _>(
                            name,
                            bind_ver,
                            qh,
                            (),
                        );
                    state.pointer_mgr = Some(mgr);
                    state.pointer_mgr_version = bind_ver;
                }
                "zwp_virtual_keyboard_manager_v1" if state.keyboard_mgr.is_none() => {
                    let mgr = registry
                        .bind::<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        );
                    state.keyboard_mgr = Some(mgr);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(removed) = state.outputs.remove(&name) {
                    if let Some(xdg) = removed.xdg_output {
                        xdg.destroy();
                    }
                    removed.output.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandVirtualInputState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(track) = state.outputs.get_mut(&global_name) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                if track.xdg_output.is_none() {
                    track.origin_x = x;
                    track.origin_y = y;
                }
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                let is_current =
                    matches!(flags, WEnum::Value(f) if f.contains(wl_output::Mode::Current));
                if (is_current || track.width == 0) && width > 0 && height > 0 {
                    track.width = width as u32;
                    track.height = height as u32;
                }
            }
            wl_output::Event::Name { name } if !name.is_empty() => {
                track.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WaylandVirtualInputState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(track) = state.outputs.get_mut(&global_name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                track.origin_x = x;
                track.origin_y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                if width > 0 && height > 0 {
                    track.width = width as u32;
                    track.height = height as u32;
                }
            }
            zxdg_output_v1::Event::Name { name } if !name.is_empty() => {
                track.name = Some(name);
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandVirtualInputState: ignore wl_seat::WlSeat);
delegate_noop!(WaylandVirtualInputState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(WaylandVirtualInputState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(WaylandVirtualInputState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(WaylandVirtualInputState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(WaylandVirtualInputState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

/// Tier 1 backend using native Wayland virtual pointer + virtual keyboard protocols.
pub struct WaylandVirtualInputBackend {
    conn: Connection,
    event_queue: EventQueue<WaylandVirtualInputState>,
    state: WaylandVirtualInputState,
    default_pointer: Option<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    output_pointers: BTreeMap<u32, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    last_pointer_output: Option<u32>,
    /// Tracks which virtual pointer (`Some(output_global)` for v2 per-output pointer, `None`
    /// for `default_pointer`) pressed each evdev mouse button so cross-display drag releases
    /// always target the originating virtual pointer.
    button_pointer_outputs: HashMap<u32, Option<u32>>,
    virtual_keyboard: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    displays: Vec<DisplayTargetGeometry>,
    pressed: PressedInputState,
    scroll_acc: ScrollDetentAccumulator,
    last_mods: XkbModifierState,
    epoch: Instant,
}

impl WaylandVirtualInputBackend {
    /// Connect to the ambient `$WAYLAND_DISPLAY` session.
    pub fn connect_env() -> Result<Self, String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("failed to connect to Wayland display: {e}"))?;
        Self::from_connection(conn)
    }

    /// Connect over an explicit Unix socket (used by in-process isolated protocol tests).
    pub fn from_socket(stream: UnixStream) -> Result<Self, String> {
        let conn = Connection::from_socket(stream)
            .map_err(|e| format!("failed to create Wayland connection from socket: {e}"))?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self, String> {
        let mut event_queue = conn.new_event_queue::<WaylandVirtualInputState>();
        let qh = event_queue.handle();
        let display = conn.display();
        let _registry = display.get_registry(&qh, ());

        let mut state = WaylandVirtualInputState::new();
        event_queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland initial registry roundtrip failed: {e}"))?;

        if state.pointer_mgr.is_none() && state.keyboard_mgr.is_none() {
            return Err(
                "Wayland compositor exposes neither zwlr_virtual_pointer_manager_v1 nor zwp_virtual_keyboard_manager_v1"
                    .to_owned(),
            );
        }

        // Bind xdg_output objects for logical multi-monitor geometry if available.
        if let Some(xdg_mgr) = state.xdg_output_mgr.clone() {
            let output_keys: Vec<u32> = state.outputs.keys().copied().collect();
            for key in output_keys {
                if let Some(track) = state.outputs.get_mut(&key) {
                    let xdg = xdg_mgr.get_xdg_output(&track.output, &qh, key);
                    track.xdg_output = Some(xdg);
                }
            }
        }
        event_queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland output metadata roundtrip failed: {e}"))?;

        let default_pointer = state
            .pointer_mgr
            .as_ref()
            .map(|mgr| mgr.create_virtual_pointer(state.seat.as_ref(), &qh, ()));

        let virtual_keyboard = match (&state.keyboard_mgr, &state.seat) {
            (Some(mgr), Some(seat)) => {
                let vkbd = mgr.create_virtual_keyboard(seat, &qh, ());
                let (fd, size) = create_memfd_with_keymap(standard_us_evdev_xkb_keymap())?;
                vkbd.keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, fd.as_fd(), size);
                Some(vkbd)
            }
            _ => None,
        };

        conn.flush()
            .map_err(|e| format!("Wayland virtual input initial flush failed: {e}"))?;

        let initial_displays = state.effective_displays();
        tracing::info!(
            has_pointer = default_pointer.is_some(),
            pointer_version = state.pointer_mgr_version,
            has_keyboard = virtual_keyboard.is_some(),
            outputs = state.outputs.len(),
            "initialized Tier 1 Wayland virtual input backend"
        );

        Ok(Self {
            conn,
            event_queue,
            state,
            default_pointer,
            output_pointers: BTreeMap::new(),
            last_pointer_output: None,
            button_pointer_outputs: HashMap::new(),
            virtual_keyboard,
            displays: initial_displays,
            pressed: PressedInputState::default(),
            scroll_acc: ScrollDetentAccumulator::default(),
            last_mods: XkbModifierState::default(),
            epoch: Instant::now(),
        })
    }

    fn timestamp_ms(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    fn flush_and_drain(&mut self) -> Result<(), String> {
        let _ = self.event_queue.dispatch_pending(&mut self.state);
        self.conn
            .flush()
            .map_err(|e| format!("Wayland virtual input flush failed: {e}"))
    }

    fn resolve_output_global_for_display(&self, display_id: &str) -> Option<u32> {
        if let Some(target_geom) = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id || d.connector_name == display_id)
            && let Some((&global_name, _)) = self.state.outputs.iter().find(|(_, track)| {
                track.name.as_deref() == Some(target_geom.connector_name.as_str())
            })
        {
            return Some(global_name);
        }

        if let Some((&global_name, _)) = self
            .state
            .outputs
            .iter()
            .find(|(_, track)| track.name.as_deref() == Some(display_id))
        {
            return Some(global_name);
        }

        if let Some(idx) = self
            .displays
            .iter()
            .position(|d| d.display_id == display_id)
            && let Some(&global_name) = self.state.outputs.keys().nth(idx)
        {
            return Some(global_name);
        }

        if let Some(idx_str) = display_id.strip_prefix("pico_phys_")
            && let Ok(idx) = idx_str.parse::<usize>()
        {
            return self.state.outputs.keys().nth(idx).copied();
        }

        if self.state.outputs.len() == 1 {
            return self.state.outputs.keys().next().copied();
        }

        None
    }

    fn ensure_v2_output_pointer(
        &mut self,
        output_global: u32,
    ) -> Option<&zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1> {
        if self.state.pointer_mgr_version < 2 {
            return None;
        }
        if !self.output_pointers.contains_key(&output_global) {
            let mgr = self.state.pointer_mgr.as_ref()?;
            let track = self.state.outputs.get(&output_global)?;
            let qh = self.event_queue.handle();
            let ptr = mgr.create_virtual_pointer_with_output(
                self.state.seat.as_ref(),
                Some(&track.output),
                &qh,
                (),
            );
            self.output_pointers.insert(output_global, ptr);
        }
        self.output_pointers.get(&output_global)
    }

    fn pointer_for_output(
        &self,
        output: Option<u32>,
    ) -> Option<&zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1> {
        if let Some(out_global) = output
            && let Some(ptr) = self.output_pointers.get(&out_global)
        {
            return Some(ptr);
        }
        self.default_pointer.as_ref()
    }

    fn active_pointer(&self) -> Option<&zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1> {
        self.pointer_for_output(self.last_pointer_output)
    }

    fn prune_removed_output_pointers(&mut self) {
        let live_globals: BTreeSet<u32> = self.state.outputs.keys().copied().collect();
        let stale: Vec<u32> = self
            .output_pointers
            .keys()
            .copied()
            .filter(|id| !live_globals.contains(id))
            .collect();
        if stale.is_empty() {
            return;
        }
        let time = self.timestamp_ms();
        for id in stale {
            let orphaned_buttons: Vec<u32> = self
                .button_pointer_outputs
                .iter()
                .filter_map(|(&btn, &owner)| if owner == Some(id) { Some(btn) } else { None })
                .collect();
            if let Some(ptr) = self.output_pointers.remove(&id) {
                if !orphaned_buttons.is_empty() {
                    for btn in &orphaned_buttons {
                        ptr.button(time, *btn, wl_pointer::ButtonState::Released);
                        self.pressed.record_button(*btn, false);
                        self.button_pointer_outputs.remove(btn);
                    }
                    ptr.frame();
                }
                ptr.destroy();
            }
            if self.last_pointer_output == Some(id) {
                self.last_pointer_output = None;
            }
        }
        // Flush orphaned button releases and pointer destruction requests promptly so the
        // compositor receives them before the next input frame.
        let _ = self.conn.flush();
    }

    /// Synchronize hot-added or removed `wl_output` globals (e.g. dynamic virtual displays)
    /// so per-output v2 virtual pointers accurately hit newly created virtual `wl_output`s.
    fn sync_wayland_outputs(&mut self) {
        let _ = self.event_queue.dispatch_pending(&mut self.state);
        let needs_refresh = self.displays.iter().any(|d| {
            !d.connector_name.is_empty()
                && !self
                    .state
                    .outputs
                    .values()
                    .any(|o| o.name.as_deref() == Some(d.connector_name.as_str()))
        }) || self.state.outputs.len() != self.displays.len();

        if needs_refresh {
            let before_globals: BTreeSet<u32> = self.state.outputs.keys().copied().collect();
            if self.event_queue.roundtrip(&mut self.state).is_ok() {
                let qh = self.event_queue.handle();
                let mut bound_new_xdg = false;
                if let Some(xdg_mgr) = self.state.xdg_output_mgr.clone() {
                    for (&key, track) in &mut self.state.outputs {
                        if track.xdg_output.is_none() {
                            track.xdg_output =
                                Some(xdg_mgr.get_xdg_output(&track.output, &qh, key));
                            bound_new_xdg = true;
                        }
                    }
                }
                let added_any = self
                    .state
                    .outputs
                    .keys()
                    .any(|k| !before_globals.contains(k));
                if added_any || bound_new_xdg {
                    let _ = self.event_queue.roundtrip(&mut self.state);
                }
            }
        }
        self.prune_removed_output_pointers();
    }
}

impl DesktopInputBackend for WaylandVirtualInputBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::WaylandVirtualInput
    }

    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        if !displays.is_empty() {
            self.displays = displays.to_vec();
        }
        self.sync_wayland_outputs();
    }

    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        let time = self.timestamp_ms();
        let nx = clamp_norm_coord(norm_x);
        let ny = clamp_norm_coord(norm_y);

        if self.state.pointer_mgr_version >= 2
            && let Some(output_global) = self.resolve_output_global_for_display(display_id)
            && let Some(ptr) = self.ensure_v2_output_pointer(output_global)
        {
            let x = map_norm_to_u32_extent(nx, VIRTUAL_ABS_EXTENT);
            let y = map_norm_to_u32_extent(ny, VIRTUAL_ABS_EXTENT);
            ptr.motion_absolute(time, x, y, VIRTUAL_ABS_EXTENT, VIRTUAL_ABS_EXTENT);
            ptr.frame();
            self.last_pointer_output = Some(output_global);
            return self.flush_and_drain();
        }

        let Some(ptr) = self.default_pointer.as_ref() else {
            return Err("Wayland virtual pointer unavailable".to_owned());
        };
        let geom_list = if self.displays.is_empty() {
            self.state.effective_displays()
        } else {
            self.displays.clone()
        };
        let (gx, gy) = map_display_norm_to_bounding_box(&geom_list, display_id, nx, ny);
        let x = map_norm_to_u32_extent(gx as f32, VIRTUAL_ABS_EXTENT);
        let y = map_norm_to_u32_extent(gy as f32, VIRTUAL_ABS_EXTENT);
        ptr.motion_absolute(time, x, y, VIRTUAL_ABS_EXTENT, VIRTUAL_ABS_EXTENT);
        ptr.frame();
        self.last_pointer_output = None;
        self.flush_and_drain()
    }

    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        let Some(ptr) = self.active_pointer() else {
            return Err("Wayland virtual pointer unavailable".to_owned());
        };
        let time = self.timestamp_ms();
        ptr.motion(time, f64::from(dx), f64::from(dy));
        ptr.frame();
        self.flush_and_drain()
    }

    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        let already_pressed = self.pressed.is_button_pressed(evdev_button);
        if pressed == already_pressed {
            // Idempotently ignore duplicate presses or orphan releases (e.g. a button that was
            // already released when its originating hot-unplugged output pointer was pruned).
            return Ok(());
        }

        let time = self.timestamp_ms();
        let target_output = if pressed {
            self.last_pointer_output
                .filter(|id| self.output_pointers.contains_key(id))
        } else {
            self.button_pointer_outputs
                .remove(&evdev_button)
                .unwrap_or(self.last_pointer_output)
        };
        let Some(ptr) = self.pointer_for_output(target_output).cloned() else {
            return Err("Wayland virtual pointer unavailable".to_owned());
        };
        self.pressed.record_button(evdev_button, pressed);
        if pressed {
            self.button_pointer_outputs
                .insert(evdev_button, target_output);
        }
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        ptr.button(time, evdev_button, state);
        ptr.frame();
        self.flush_and_drain()
    }

    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        let emit_v = dy.is_finite() && dy.abs() > f32::EPSILON;
        let emit_h = dx.is_finite() && dx.abs() > f32::EPSILON;
        if !emit_v && !emit_h {
            return Ok(());
        }
        let Some(ptr) = self.active_pointer().cloned() else {
            return Err("Wayland virtual pointer unavailable".to_owned());
        };
        let time = self.timestamp_ms();
        // Wayland vertical axis positive = scroll DOWN; PICO positive = scroll UP.
        let (discrete_x, discrete_y) = self.scroll_acc.take_steps(
            if emit_h { f64::from(dx) } else { 0.0 },
            if emit_v { -f64::from(dy) } else { 0.0 },
        );
        ptr.axis_source(wl_pointer::AxisSource::Wheel);

        if emit_v {
            let wl_val = -f64::from(dy) * SCROLL_PIXELS_PER_DETENT;
            if discrete_y != 0 {
                ptr.axis_discrete(time, wl_pointer::Axis::VerticalScroll, wl_val, discrete_y);
            } else {
                ptr.axis(time, wl_pointer::Axis::VerticalScroll, wl_val);
            }
        }
        if emit_h {
            let wl_val = f64::from(dx) * SCROLL_PIXELS_PER_DETENT;
            if discrete_x != 0 {
                ptr.axis_discrete(time, wl_pointer::Axis::HorizontalScroll, wl_val, discrete_x);
            } else {
                ptr.axis(time, wl_pointer::Axis::HorizontalScroll, wl_val);
            }
        }

        ptr.frame();
        self.flush_and_drain()
    }

    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        let mods = self.pressed.record_key(evdev_key, pressed);
        let Some(vkbd) = self.virtual_keyboard.as_ref() else {
            return Err("Wayland virtual keyboard unavailable".to_owned());
        };
        let time = self.timestamp_ms();
        let state = if pressed { 1u32 } else { 0u32 };
        vkbd.key(time, u32::from(evdev_key), state);
        if mods != self.last_mods {
            vkbd.modifiers(mods.depressed, mods.latched, mods.locked, mods.group);
            self.last_mods = mods;
        }
        self.flush_and_drain()
    }

    fn release_all(&mut self) -> Result<(), String> {
        self.scroll_acc.reset();
        let (buttons, keys) = self.pressed.take_all_pressed();
        let mut button_owners = std::mem::take(&mut self.button_pointer_outputs);
        if buttons.is_empty() && keys.is_empty() && self.last_mods.depressed == 0 {
            return Ok(());
        }
        let time = self.timestamp_ms();
        if !buttons.is_empty() {
            let mut grouped: BTreeMap<Option<u32>, Vec<u32>> = BTreeMap::new();
            for btn in buttons {
                let owner = button_owners
                    .remove(&btn)
                    .unwrap_or(self.last_pointer_output);
                grouped.entry(owner).or_default().push(btn);
            }
            for (owner, group_btns) in grouped {
                if let Some(ptr) = self.pointer_for_output(owner) {
                    for btn in group_btns {
                        ptr.button(time, btn, wl_pointer::ButtonState::Released);
                    }
                    ptr.frame();
                }
            }
        }
        if (!keys.is_empty() || self.last_mods.depressed != 0)
            && let Some(vkbd) = self.virtual_keyboard.as_ref()
        {
            for k in keys {
                vkbd.key(time, u32::from(k), 0);
            }
            let cleared_mods = self.pressed.modifier_state();
            if cleared_mods != self.last_mods {
                vkbd.modifiers(
                    cleared_mods.depressed,
                    cleared_mods.latched,
                    cleared_mods.locked,
                    cleared_mods.group,
                );
                self.last_mods = cleared_mods;
            }
        }
        self.flush_and_drain()
    }
}

impl Drop for WaylandVirtualInputBackend {
    fn drop(&mut self) {
        let _ = self.release_all();
        for (_, ptr) in std::mem::take(&mut self.output_pointers) {
            ptr.destroy();
        }
        if let Some(ptr) = self.default_pointer.take() {
            ptr.destroy();
        }
        if let Some(vkbd) = self.virtual_keyboard.take() {
            vkbd.destroy();
        }
        let _ = self.conn.flush();
    }
}

// =============================================================================
// Tier 2A: Pure Rust `reis` EIS sender client (shared by Portal & unit tests)
// =============================================================================

/// Pure Rust `libei`/EIS sender client over a Unix stream FD.
pub struct EiInputClient {
    context: ei::Context,
    converter: EiEventConverter,
    connection: EiConnection,
    pointer_abs_devices: Vec<EiDevice>,
    pointer_rel_device: Option<EiDevice>,
    button_device: Option<EiDevice>,
    scroll_device: Option<EiDevice>,
    keyboard_device: Option<EiDevice>,
    emulating_devices: Vec<EiDevice>,
    emulation_seq: u32,
    displays: Vec<DisplayTargetGeometry>,
    pressed: PressedInputState,
    scroll_acc: ScrollDetentAccumulator,
    epoch: Instant,
}

impl EiInputClient {
    /// Complete the EIS handshake, bind Seat capabilities, and wait for devices to become resumed.
    pub fn from_stream(stream: UnixStream, client_name: &str) -> Result<Self, String> {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));

        let context = ei::Context::new(stream)
            .map_err(|e| format!("failed to create reis::ei::Context: {e}"))?;
        let resp = ei_handshake_blocking(&context, client_name, ei::handshake::ContextType::Sender)
            .map_err(|e| format!("EIS handshake failed: {e}"))?;

        let converter = EiEventConverter::new(&context, resp);
        let connection = converter.connection().clone();

        let mut client = Self {
            context,
            converter,
            connection,
            pointer_abs_devices: Vec::new(),
            pointer_rel_device: None,
            button_device: None,
            scroll_device: None,
            keyboard_device: None,
            emulating_devices: Vec::new(),
            emulation_seq: 0,
            displays: Vec::new(),
            pressed: PressedInputState::default(),
            scroll_acc: ScrollDetentAccumulator::default(),
            epoch: Instant::now(),
        };

        client.wait_for_initial_devices(Duration::from_millis(1500))?;
        Ok(client)
    }

    fn wait_for_initial_devices(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut bound_seat = false;

        while Instant::now() < deadline {
            self.poll_incoming_once(Duration::from_millis(40))?;
            while let Some(ev) = self.converter.next_event() {
                match ev {
                    EiEvent::SeatAdded(added) => {
                        added.seat.bind_capabilities(
                            DeviceCapability::Pointer
                                | DeviceCapability::PointerAbsolute
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll
                                | DeviceCapability::Keyboard,
                        );
                        bound_seat = true;
                        let _ = self.connection.flush();
                    }
                    EiEvent::DeviceAdded(added) => {
                        self.register_device(added.device);
                    }
                    EiEvent::DeviceResumed(resumed) => {
                        self.register_device(resumed.device.clone());
                        self.ensure_emulating(&resumed.device);
                    }
                    EiEvent::DevicePaused(paused) => {
                        self.stop_emulating_device(&paused.device);
                    }
                    EiEvent::DeviceRemoved(removed) => {
                        self.remove_device(&removed.device);
                    }
                    EiEvent::Disconnected(disc) => {
                        return Err(format!(
                            "EIS server disconnected during setup: {:?} ({:?})",
                            disc.reason, disc.explanation
                        ));
                    }
                    _ => {}
                }
            }
            if bound_seat && !self.emulating_devices.is_empty() {
                // Drain any remaining queued devices in a quick non-blocking pass.
                let _ = self.poll_incoming_once(Duration::from_millis(20));
                self.drain_events_nonblocking();
                break;
            }
        }

        if self.pointer_abs_devices.is_empty()
            && self.pointer_rel_device.is_none()
            && self.button_device.is_none()
            && self.keyboard_device.is_none()
        {
            return Err("EIS server advertised no usable pointer or keyboard devices".to_owned());
        }
        Ok(())
    }

    fn drain_pending_context_events(&mut self) -> Result<usize, String> {
        let mut count = 0usize;
        while let Some(res) = self.context.pending_event() {
            match res {
                reis::PendingRequestResult::Request(event) => {
                    self.converter
                        .handle_event(event)
                        .map_err(|e| format!("EIS protocol event error: {e}"))?;
                    count += 1;
                }
                reis::PendingRequestResult::ParseError(err) => {
                    return Err(format!("EIS protocol parse error: {err:?}"));
                }
                reis::PendingRequestResult::InvalidObject(id) => {
                    tracing::trace!(object_id = id, "ignoring EIS event for unknown object");
                }
            }
        }
        Ok(count)
    }

    fn poll_incoming_once(&mut self, wait: Duration) -> Result<(), String> {
        // First drain events already buffered in `ei::Context` (for example events read in the
        // same syscall as `ei_handshake.connection`).
        if self.drain_pending_context_events()? > 0 {
            return Ok(());
        }
        let mut pfd = libc::pollfd {
            fd: self.context.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = wait.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: `&raw mut pfd` points to a valid single-element `libc::pollfd` with an open
        // socket descriptor owned by `self.context` for the duration of the `poll` call.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
        if rc <= 0 {
            return Ok(());
        }
        match self.context.read() {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(format!("EIS socket read error: {e}")),
        }
        let _ = self.drain_pending_context_events()?;
        Ok(())
    }

    fn drain_events_nonblocking(&mut self) {
        let _ = self.poll_incoming_once(Duration::from_millis(0));
        while let Some(ev) = self.converter.next_event() {
            match ev {
                EiEvent::SeatAdded(added) => {
                    added.seat.bind_capabilities(
                        DeviceCapability::Pointer
                            | DeviceCapability::PointerAbsolute
                            | DeviceCapability::Button
                            | DeviceCapability::Scroll
                            | DeviceCapability::Keyboard,
                    );
                    let _ = self.connection.flush();
                }
                EiEvent::DeviceAdded(added) => {
                    self.register_device(added.device);
                }
                EiEvent::DeviceResumed(resumed) => {
                    self.register_device(resumed.device.clone());
                    self.ensure_emulating(&resumed.device);
                }
                EiEvent::DevicePaused(paused) => {
                    self.stop_emulating_device(&paused.device);
                }
                EiEvent::DeviceRemoved(removed) => {
                    self.remove_device(&removed.device);
                }
                _ => {}
            }
        }
    }

    fn register_device(&mut self, device: EiDevice) {
        if device.has_capability(DeviceCapability::PointerAbsolute)
            && !self.pointer_abs_devices.iter().any(|d| d == &device)
        {
            self.pointer_abs_devices.push(device.clone());
        }
        if device.has_capability(DeviceCapability::Pointer) && self.pointer_rel_device.is_none() {
            self.pointer_rel_device = Some(device.clone());
        }
        if device.has_capability(DeviceCapability::Button) && self.button_device.is_none() {
            self.button_device = Some(device.clone());
        }
        if device.has_capability(DeviceCapability::Scroll) && self.scroll_device.is_none() {
            self.scroll_device = Some(device.clone());
        }
        if device.has_capability(DeviceCapability::Keyboard) && self.keyboard_device.is_none() {
            self.keyboard_device = Some(device);
        }
    }

    fn remove_device(&mut self, device: &EiDevice) {
        self.emulating_devices.retain(|d| d != device);
        self.pointer_abs_devices.retain(|d| d != device);
        if self.pointer_rel_device.as_ref() == Some(device) {
            self.pointer_rel_device = None;
        }
        if self.button_device.as_ref() == Some(device) {
            self.button_device = None;
        }
        if self.scroll_device.as_ref() == Some(device) {
            self.scroll_device = None;
        }
        if self.keyboard_device.as_ref() == Some(device) {
            self.keyboard_device = None;
        }
    }

    fn ensure_emulating(&mut self, device: &EiDevice) {
        if self.emulating_devices.iter().any(|d| d == device) {
            return;
        }
        self.emulation_seq = self.emulation_seq.wrapping_add(1);
        device
            .device()
            .start_emulating(self.connection.serial(), self.emulation_seq);
        self.emulating_devices.push(device.clone());
        let _ = self.connection.flush();
    }

    fn stop_emulating_device(&mut self, device: &EiDevice) {
        if let Some(pos) = self.emulating_devices.iter().position(|d| d == device) {
            self.emulating_devices.remove(pos);
            device.device().stop_emulating(self.connection.serial());
            let _ = self.connection.flush();
        }
    }

    fn timestamp_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn resolve_ei_absolute_device_and_coords(
        &self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(EiDevice, f32, f32), String> {
        let candidates: Vec<&EiDevice> = self
            .pointer_abs_devices
            .iter()
            .filter(|d| d.interface::<ei::PointerAbsolute>().is_some())
            .collect();
        if candidates.is_empty() {
            return Err("EIS PointerAbsolute device unavailable".to_owned());
        }

        let nx = f64::from(clamp_norm_coord(norm_x));
        let ny = f64::from(clamp_norm_coord(norm_y));
        let target_display = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id || d.connector_name == display_id);

        let all_regions: Vec<(&EiDevice, &reis::event::Region)> = candidates
            .iter()
            .flat_map(|dev| dev.regions().iter().map(move |r| (*dev, r)))
            .collect();

        if !all_regions.is_empty() {
            let selected = all_regions
                .iter()
                .find(|(_, r)| r.mapping_id.as_deref() == Some(display_id))
                .or_else(|| {
                    target_display
                        .filter(|d| !d.connector_name.is_empty())
                        .and_then(|d| {
                            all_regions.iter().find(|(_, r)| {
                                r.mapping_id.as_deref() == Some(d.connector_name.as_str())
                            })
                        })
                })
                .or_else(|| {
                    target_display.and_then(|d| {
                        all_regions.iter().find(|(_, r)| {
                            i64::from(r.x) == i64::from(d.origin_x)
                                && i64::from(r.y) == i64::from(d.origin_y)
                                && u64::from(r.width) == u64::from(d.width)
                                && u64::from(r.height) == u64::from(d.height)
                        })
                    })
                })
                .or_else(|| {
                    target_display.and_then(|d| {
                        all_regions.iter().find(|(_, r)| {
                            i64::from(r.x) == i64::from(d.origin_x)
                                && i64::from(r.y) == i64::from(d.origin_y)
                        })
                    })
                })
                .or_else(|| {
                    self.displays
                        .iter()
                        .position(|d| d.display_id == display_id)
                        .and_then(|idx| all_regions.get(idx))
                })
                .or_else(|| {
                    display_id
                        .strip_prefix("pico_phys_")
                        .and_then(|s| s.parse::<usize>().ok())
                        .and_then(|idx| all_regions.get(idx))
                })
                .unwrap_or(&all_regions[0]);
            let (dev, region) = *selected;
            let x = f64::from(region.x) + nx * f64::from(region.width.max(1));
            let y = f64::from(region.y) + ny * f64::from(region.height.max(1));
            return Ok((dev.clone(), x as f32, y as f32));
        }

        let dev = candidates[0];
        if let Some((w, h)) = dev.dimensions() {
            let (gx, gy) =
                map_display_norm_to_bounding_box(&self.displays, display_id, norm_x, norm_y);
            return Ok((
                dev.clone(),
                (gx * f64::from(w.max(1))) as f32,
                (gy * f64::from(h.max(1))) as f32,
            ));
        }
        let target = target_display.or_else(|| self.displays.first());
        if let Some(d) = target {
            let x = f64::from(d.origin_x) + nx * f64::from(d.width.max(1));
            let y = f64::from(d.origin_y) + ny * f64::from(d.height.max(1));
            Ok((dev.clone(), x as f32, y as f32))
        } else {
            Ok((dev.clone(), (nx * 1920.0) as f32, (ny * 1080.0) as f32))
        }
    }
}

impl DesktopInputBackend for EiInputClient {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::PortalRemoteDesktopEis
    }

    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        if !displays.is_empty() {
            self.displays = displays.to_vec();
        }
    }

    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.drain_events_nonblocking();
        let (dev, x, y) = self.resolve_ei_absolute_device_and_coords(display_id, norm_x, norm_y)?;
        let Some(ptr_abs) = dev.interface::<ei::PointerAbsolute>() else {
            return Err("EIS device missing ei_pointer_absolute interface".to_owned());
        };
        self.ensure_emulating(&dev);
        ptr_abs.motion_absolute(x, y);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.drain_events_nonblocking();
        let Some(dev) = self.pointer_rel_device.clone() else {
            return Err("EIS relative Pointer device unavailable".to_owned());
        };
        let Some(ptr) = dev.interface::<ei::Pointer>() else {
            return Err("EIS device missing ei_pointer interface".to_owned());
        };
        self.ensure_emulating(&dev);
        ptr.motion_relative(dx, dy);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.pressed.record_button(evdev_button, pressed);
        self.drain_events_nonblocking();
        let Some(dev) = self.button_device.clone() else {
            return Err("EIS Button device unavailable".to_owned());
        };
        let Some(btn) = dev.interface::<ei::Button>() else {
            return Err("EIS device missing ei_button interface".to_owned());
        };
        self.ensure_emulating(&dev);
        let state = if pressed {
            ei::button::ButtonState::Press
        } else {
            ei::button::ButtonState::Released
        };
        btn.button(evdev_button, state);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        let emit_h = dx.is_finite() && dx.abs() > f32::EPSILON;
        let emit_v = dy.is_finite() && dy.abs() > f32::EPSILON;
        if !emit_h && !emit_v {
            return Ok(());
        }
        self.drain_events_nonblocking();
        let Some(dev) = self.scroll_device.clone() else {
            return Err("EIS Scroll device unavailable".to_owned());
        };
        let Some(scroll) = dev.interface::<ei::Scroll>() else {
            return Err("EIS device missing ei_scroll interface".to_owned());
        };
        // Per libei specification, `ei_scroll.scroll_discrete` uses 120 units per logical wheel
        // click (positive Y = scroll DOWN; PICO positive Y = scroll UP). Fractional detents
        // accumulate across frames so small sub-unit ticks are never dropped.
        let v120_x = if emit_h {
            f64::from(dx) * f64::from(SCROLL_VALUE120_PER_DETENT)
        } else {
            0.0
        };
        let v120_y = if emit_v {
            -f64::from(dy) * f64::from(SCROLL_VALUE120_PER_DETENT)
        } else {
            0.0
        };
        let (disc_x, disc_y) = self.scroll_acc.take_steps(v120_x, v120_y);
        if disc_x == 0 && disc_y == 0 {
            return Ok(());
        }
        self.ensure_emulating(&dev);
        scroll.scroll_discrete(disc_x, disc_y);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        let _ = self.pressed.record_key(evdev_key, pressed);
        self.drain_events_nonblocking();
        let Some(dev) = self.keyboard_device.clone() else {
            return Err("EIS Keyboard device unavailable".to_owned());
        };
        let Some(kbd) = dev.interface::<ei::Keyboard>() else {
            return Err("EIS device missing ei_keyboard interface".to_owned());
        };
        self.ensure_emulating(&dev);
        let state = if pressed {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        kbd.key(u32::from(evdev_key), state);
        dev.device()
            .frame(self.connection.serial(), self.timestamp_us());
        self.connection
            .flush()
            .map_err(|e| format!("EIS flush failed: {e}"))
    }

    fn release_all(&mut self) -> Result<(), String> {
        self.scroll_acc.reset();
        let (buttons, keys) = self.pressed.take_all_pressed();
        let serial = self.connection.serial();
        let ts = self.timestamp_us();

        if !buttons.is_empty()
            && let Some(dev) = self.button_device.clone()
            && let Some(btn) = dev.interface::<ei::Button>()
        {
            for b in buttons {
                btn.button(b, ei::button::ButtonState::Released);
            }
            dev.device().frame(serial, ts);
        }
        if !keys.is_empty()
            && let Some(dev) = self.keyboard_device.clone()
            && let Some(kbd) = dev.interface::<ei::Keyboard>()
        {
            for k in keys {
                kbd.key(u32::from(k), ei::keyboard::KeyState::Released);
            }
            dev.device().frame(serial, ts);
        }
        let _ = self.connection.flush();
        Ok(())
    }
}

impl Drop for EiInputClient {
    fn drop(&mut self) {
        let _ = self.release_all();
        let serial = self.connection.serial();
        for dev in std::mem::take(&mut self.emulating_devices) {
            dev.device().stop_emulating(serial);
        }
        let _ = self.connection.flush();
    }
}

// =============================================================================
// Tier 2B: XDG RemoteDesktop Portal (ConnectToEIS -> DBus Notify* fallback)
// =============================================================================

#[derive(Clone, Debug)]
struct PortalRemoteStreamTarget {
    stream_id: u32,
    mapping_id: Option<String>,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
}

enum PortalTransport {
    Eis(Box<EiInputClient>),
    DbusNotify {
        streams: Vec<PortalRemoteStreamTarget>,
        displays: Vec<DisplayTargetGeometry>,
        pressed: PressedInputState,
        scroll_acc: ScrollDetentAccumulator,
    },
}

/// Tier 2 backend backed by `org.freedesktop.portal.RemoteDesktop`.
pub struct PortalRemoteDesktopBackend {
    rt: tokio::runtime::Runtime,
    conn: zbus::Connection,
    session_handle: OwnedObjectPath,
    restore_token: Option<String>,
    transport: PortalTransport,
}

impl PortalRemoteDesktopBackend {
    /// Open an XDG RemoteDesktop Portal session (keyboard + pointer, `persist_mode = 2`),
    /// preferring `ConnectToEIS` (`reis`) and falling back to DBus `Notify*` calls when valid
    /// non-zero ScreenCast streams are negotiated on the same Portal session.
    pub fn connect(restore_token: Option<&str>) -> Result<Self, String> {
        Self::connect_internal(
            None,
            restore_token,
            PORTAL_RD_NON_INTERACTIVE_TIMEOUT,
            PORTAL_RD_START_TIMEOUT,
            None,
        )
    }

    /// Open a RemoteDesktop Portal session with an optional cancellation channel so daemon
    /// shutdown immediately aborts in-flight Portal prompts and closes any open session.
    pub fn connect_with_cancel(
        restore_token: Option<&str>,
        cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Self, String> {
        Self::connect_internal(
            None,
            restore_token,
            PORTAL_RD_NON_INTERACTIVE_TIMEOUT,
            PORTAL_RD_START_TIMEOUT,
            cancel_rx,
        )
    }

    /// Connect to an explicit D-Bus address with custom timeouts and cancellation (used by
    /// isolated private `dbus-daemon` regression tests).
    pub fn connect_with_bus_address_and_timeouts(
        bus_address: &str,
        restore_token: Option<&str>,
        non_interactive_timeout: Duration,
        start_timeout: Duration,
        cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Self, String> {
        Self::connect_internal(
            Some(bus_address),
            restore_token,
            non_interactive_timeout,
            start_timeout,
            cancel_rx,
        )
    }

    fn connect_internal(
        bus_address: Option<&str>,
        restore_token: Option<&str>,
        non_interactive_timeout: Duration,
        start_timeout: Duration,
        mut cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Self, String> {
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            return Err("RemoteDesktop Portal connect cancelled before start".to_owned());
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("failed to build Portal RemoteDesktop tokio runtime: {e}"))?;

        let (conn, session_handle, new_restore_token, transport) = rt.block_on(async {
            let conn = connect_portal_bus_async(bus_address, non_interactive_timeout).await?;

            let unique_name = conn
                .unique_name()
                .ok_or_else(|| "DBus connection has no unique name".to_owned())?
                .as_str()
                .to_owned();
            let pid = std::process::id();
            let rd_proxy = build_rd_proxy_async(&conn).await?;

            // =========================================================================
            // Phase 1 (standard EIS primary path): CreateSession -> SelectDevices ->
            // Start -> ConnectToEIS with ZERO ScreenCast calls.
            // =========================================================================
            let phase1_seq = next_portal_rd_token_id();
            let phase1_session = create_rd_session_async(
                &conn,
                &rd_proxy,
                &unique_name,
                pid,
                phase1_seq,
                non_interactive_timeout,
                cancel_rx.as_mut(),
            )
            .await?;

            enum Phase1Outcome {
                EisReady {
                    session_handle: OwnedObjectPath,
                    restore_token: Option<String>,
                    client: Box<EiInputClient>,
                },
                FallbackToDbus {
                    phase1_restore_token: Option<String>,
                    eis_reason: String,
                },
            }

            let phase1_res: Result<Phase1Outcome, String> = async {
                let session_path_ref: ObjectPath<'_> = phase1_session.as_ref();

                // 1.2 RemoteDesktop.SelectDevices (KEYBOARD=1 | POINTER=2 = 3, persist_mode = 2)
                select_rd_devices_async(
                    &conn,
                    &rd_proxy,
                    &session_path_ref,
                    &unique_name,
                    pid,
                    phase1_seq,
                    restore_token,
                    non_interactive_timeout,
                    cancel_rx.as_mut(),
                )
                .await?;

                // 1.3 RemoteDesktop.Start (NO ScreenCast.SelectSources called in Phase 1).
                //     If the user cancels/rejects (code != 0) or Start times out / fails, return
                //     immediately without opening a second authorization prompt.
                let start_results = start_rd_session_async(
                    &conn,
                    &rd_proxy,
                    &session_path_ref,
                    &unique_name,
                    pid,
                    phase1_seq,
                    start_timeout,
                    cancel_rx.as_mut(),
                )
                .await?;

                let phase1_restore_token = start_results
                    .get("restore_token")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);

                // 1.4 RemoteDesktop.ConnectToEIS
                let eis_opts: HashMap<&str, Value<'_>> = HashMap::new();
                let eis_body = (session_path_ref.clone(), eis_opts);
                let mut cancel_ref = cancel_rx.as_mut();
                let eis_call = tokio::select! {
                    res = rd_proxy.call::<_, _, ZbusOwnedFd>("ConnectToEIS", &eis_body) => Some(res),
                    () = wait_cancelled(&mut cancel_ref) => {
                        return Err("RemoteDesktop.ConnectToEIS cancelled".to_owned());
                    }
                    () = tokio::time::sleep(non_interactive_timeout) => None,
                };

                match eis_call {
                    Some(Ok(zbus_fd)) => {
                        let owned_fd: OwnedFd = zbus_fd.into();
                        let stream = UnixStream::from(owned_fd);
                        match EiInputClient::from_stream(stream, "pico-rs-desktop-input") {
                            Ok(client) => {
                                tracing::info!(
                                    "initialized Tier 2 RemoteDesktop Portal + EIS backend"
                                );
                                Ok(Phase1Outcome::EisReady {
                                    session_handle: phase1_session.clone(),
                                    restore_token: phase1_restore_token,
                                    client: Box::new(client),
                                })
                            }
                            Err(err) => {
                                tracing::warn!(
                                    ?err,
                                    "RemoteDesktop ConnectToEIS handshake failed; closing Portal session"
                                );
                                Err(format!("RemoteDesktop EIS handshake failed: {err}"))
                            }
                        }
                    }
                    Some(Err(err)) => Ok(Phase1Outcome::FallbackToDbus {
                        phase1_restore_token,
                        eis_reason: err.to_string(),
                    }),
                    None => Ok(Phase1Outcome::FallbackToDbus {
                        phase1_restore_token,
                        eis_reason: format!(
                            "timed out calling RemoteDesktop.ConnectToEIS ({non_interactive_timeout:?})"
                        ),
                    }),
                }
            }
            .await;

            let (phase1_restore_token, eis_reason) = match phase1_res {
                Ok(Phase1Outcome::EisReady {
                    session_handle,
                    restore_token,
                    client,
                }) => {
                    return Ok((
                        conn,
                        session_handle,
                        restore_token,
                        PortalTransport::Eis(client),
                    ));
                }
                Ok(Phase1Outcome::FallbackToDbus {
                    phase1_restore_token,
                    eis_reason,
                }) => {
                    // Cleanly close the Phase 1 session before opening the Phase 2 DBus fallback session.
                    close_portal_session_async(&conn, &phase1_session).await;
                    (phase1_restore_token, eis_reason)
                }
                Err(err) => {
                    close_portal_session_async(&conn, &phase1_session).await;
                    return Err(err);
                }
            };

            if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                return Err(
                    "RemoteDesktop Portal DBus fallback cancelled before Phase 2 session"
                        .to_owned(),
                );
            }

            tracing::info!(
                reason = %eis_reason,
                "RemoteDesktop ConnectToEIS unavailable after Phase 1 Start; opening Phase 2 session with ScreenCast.SelectSources for DBus Notify* fallback"
            );

            // =========================================================================
            // Phase 2 (on-demand DBus Notify* fallback): CreateSession ->
            // RemoteDesktop.SelectDevices (reusing restore_token) ->
            // ScreenCast.SelectSources -> RemoteDesktop.Start -> strict stream validation.
            // =========================================================================
            let phase2_seq = next_portal_rd_token_id();
            let phase2_session = create_rd_session_async(
                &conn,
                &rd_proxy,
                &unique_name,
                pid,
                phase2_seq,
                non_interactive_timeout,
                cancel_rx.as_mut(),
            )
            .await?;

            let phase2_res: Result<(Option<String>, PortalTransport), String> = async {
                let session_path_ref: ObjectPath<'_> = phase2_session.as_ref();
                let effective_input_token = phase1_restore_token.as_deref().or(restore_token);

                select_rd_devices_async(
                    &conn,
                    &rd_proxy,
                    &session_path_ref,
                    &unique_name,
                    pid,
                    phase2_seq,
                    effective_input_token,
                    non_interactive_timeout,
                    cancel_rx.as_mut(),
                )
                .await?;

                let sc_proxy = build_sc_proxy_async(&conn).await?;
                let sc_token = format!("pico_rd_scsel_{pid}_{phase2_seq}");
                let sc_req_path = portal_request_path_for_sender(&unique_name, &sc_token);
                let _ = call_portal_request_cancellable(
                    &conn,
                    &sc_req_path,
                    non_interactive_timeout,
                    cancel_rx.as_mut(),
                    || async {
                        let mut sc_opts: HashMap<&str, Value<'_>> = HashMap::new();
                        sc_opts.insert("handle_token", Value::from(sc_token.as_str()));
                        sc_opts.insert("types", Value::from(PORTAL_SCREENCAST_SOURCE_MONITOR));
                        sc_opts.insert("multiple", Value::from(true));
                        sc_proxy
                            .call::<_, _, OwnedObjectPath>(
                                "SelectSources",
                                &(session_path_ref.clone(), sc_opts),
                            )
                            .await
                            .map_err(|e| format!("ScreenCast.SelectSources failed: {e}"))
                    },
                )
                .await?;

                let start_results = start_rd_session_async(
                    &conn,
                    &rd_proxy,
                    &session_path_ref,
                    &unique_name,
                    pid,
                    phase2_seq,
                    start_timeout,
                    cancel_rx.as_mut(),
                )
                .await?;

                let phase2_restore_token = start_results
                    .get("restore_token")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or(phase1_restore_token);

                let streams = parse_portal_remote_streams(&start_results);
                if streams.is_empty() {
                    tracing::warn!(
                        "RemoteDesktop Phase 2 Start returned no valid non-zero ScreenCast stream with positive size; closing session and falling back"
                    );
                    return Err(
                        "RemoteDesktop DBus fallback lacks a valid non-zero ScreenCast stream with positive size"
                            .to_owned(),
                    );
                }

                tracing::info!(
                    stream_count = streams.len(),
                    "initialized Tier 2 RemoteDesktop Portal DBus Notify* fallback backend"
                );
                Ok((
                    phase2_restore_token,
                    PortalTransport::DbusNotify {
                        streams,
                        displays: Vec::new(),
                        pressed: PressedInputState::default(),
                        scroll_acc: ScrollDetentAccumulator::default(),
                    },
                ))
            }
            .await;

            match phase2_res {
                Ok((new_restore_token, transport)) => {
                    Ok((conn, phase2_session, new_restore_token, transport))
                }
                Err(err) => {
                    close_portal_session_async(&conn, &phase2_session).await;
                    Err(err)
                }
            }
        })?;

        Ok(Self {
            rt,
            conn,
            session_handle,
            restore_token: new_restore_token,
            transport,
        })
    }

    pub fn restore_token(&self) -> Option<&str> {
        self.restore_token.as_deref()
    }
}

async fn connect_portal_bus_async(
    bus_address: Option<&str>,
    method_timeout: Duration,
) -> Result<zbus::Connection, String> {
    let builder = match bus_address {
        Some(addr) => zbus::connection::Builder::address(addr)
            .map_err(|e| format!("invalid custom DBus address: {e}"))?,
        None => zbus::connection::Builder::session()
            .map_err(|e| format!("failed to build DBus session connection: {e}"))?,
    };
    builder
        .method_timeout(method_timeout)
        .build()
        .await
        .map_err(|e| format!("failed to connect to session DBus: {e}"))
}

async fn build_rd_proxy_async(conn: &zbus::Connection) -> Result<zbus::Proxy<'_>, String> {
    zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination("org.freedesktop.portal.Desktop")
        .map_err(|e| format!("failed to build RemoteDesktop proxy: {e}"))?
        .path("/org/freedesktop/portal/desktop")
        .map_err(|e| format!("failed to build RemoteDesktop proxy: {e}"))?
        .interface("org.freedesktop.portal.RemoteDesktop")
        .map_err(|e| format!("failed to build RemoteDesktop proxy: {e}"))?
        .build()
        .await
        .map_err(|e| format!("failed to build RemoteDesktop proxy: {e}"))
}

async fn build_sc_proxy_async(conn: &zbus::Connection) -> Result<zbus::Proxy<'_>, String> {
    zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination("org.freedesktop.portal.Desktop")
        .map_err(|e| format!("failed to build ScreenCast proxy: {e}"))?
        .path("/org/freedesktop/portal/desktop")
        .map_err(|e| format!("failed to build ScreenCast proxy: {e}"))?
        .interface("org.freedesktop.portal.ScreenCast")
        .map_err(|e| format!("failed to build ScreenCast proxy: {e}"))?
        .build()
        .await
        .map_err(|e| format!("failed to build ScreenCast proxy: {e}"))
}

async fn create_rd_session_async(
    conn: &zbus::Connection,
    rd_proxy: &zbus::Proxy<'_>,
    unique_name: &str,
    pid: u32,
    seq: u64,
    timeout: Duration,
    cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<OwnedObjectPath, String> {
    let create_token = format!("pico_rd_create_{pid}_{seq}");
    let session_token = format!("pico_rd_sess_{pid}_{seq}");
    let create_req_path = portal_request_path_for_sender(unique_name, &create_token);
    let create_results =
        call_portal_request_cancellable(conn, &create_req_path, timeout, cancel_rx, || async {
            let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
            create_opts.insert("handle_token", Value::from(create_token.as_str()));
            create_opts.insert("session_handle_token", Value::from(session_token.as_str()));
            rd_proxy
                .call::<_, _, OwnedObjectPath>("CreateSession", &(create_opts,))
                .await
                .map_err(|e| format!("RemoteDesktop.CreateSession failed: {e}"))
        })
        .await?;
    extract_portal_session_handle(&create_results)
}

#[allow(clippy::too_many_arguments)]
async fn select_rd_devices_async(
    conn: &zbus::Connection,
    rd_proxy: &zbus::Proxy<'_>,
    session_path: &ObjectPath<'_>,
    unique_name: &str,
    pid: u32,
    seq: u64,
    restore_token: Option<&str>,
    timeout: Duration,
    cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<(), String> {
    let select_token = format!("pico_rd_select_{pid}_{seq}");
    let select_req_path = portal_request_path_for_sender(unique_name, &select_token);
    let _ = call_portal_request_cancellable(conn, &select_req_path, timeout, cancel_rx, || async {
        let mut select_opts: HashMap<&str, Value<'_>> = HashMap::new();
        select_opts.insert("handle_token", Value::from(select_token.as_str()));
        select_opts.insert("types", Value::from(3u32));
        select_opts.insert("persist_mode", Value::from(2u32));
        if let Some(tok) = restore_token
            && !tok.is_empty()
        {
            select_opts.insert("restore_token", Value::from(tok));
        }
        rd_proxy
            .call::<_, _, OwnedObjectPath>("SelectDevices", &(session_path.clone(), select_opts))
            .await
            .map_err(|e| format!("RemoteDesktop.SelectDevices failed: {e}"))
    })
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn start_rd_session_async(
    conn: &zbus::Connection,
    rd_proxy: &zbus::Proxy<'_>,
    session_path: &ObjectPath<'_>,
    unique_name: &str,
    pid: u32,
    seq: u64,
    timeout: Duration,
    cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<HashMap<String, OwnedValue>, String> {
    let start_token = format!("pico_rd_start_{pid}_{seq}");
    let start_req_path = portal_request_path_for_sender(unique_name, &start_token);
    call_portal_request_cancellable(conn, &start_req_path, timeout, cancel_rx, || async {
        let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        start_opts.insert("handle_token", Value::from(start_token.as_str()));
        rd_proxy
            .call::<_, _, OwnedObjectPath>("Start", &(session_path.clone(), "", start_opts))
            .await
            .map_err(|e| format!("RemoteDesktop.Start failed: {e}"))
    })
    .await
}

async fn close_portal_session_async(conn: &zbus::Connection, session_handle: &OwnedObjectPath) {
    let builder = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No);
    if let Ok(builder) = builder.destination("org.freedesktop.portal.Desktop")
        && let Ok(builder) = builder.path(session_handle.as_str())
        && let Ok(builder) = builder.interface("org.freedesktop.portal.Session")
        && let Ok(proxy) = builder.build().await
    {
        let _ = tokio::time::timeout(Duration::from_secs(2), proxy.call::<_, _, ()>("Close", &()))
            .await;
    }
}

fn extract_portal_session_handle(
    results: &HashMap<String, OwnedValue>,
) -> Result<OwnedObjectPath, String> {
    let raw = results
        .get("session_handle")
        .ok_or_else(|| "RemoteDesktop.CreateSession response missing session_handle".to_owned())?;
    if let Ok(p) = OwnedObjectPath::try_from(raw.clone()) {
        return Ok(p);
    }
    if let Ok(s) = <&str>::try_from(raw) {
        return OwnedObjectPath::try_from(s.to_owned())
            .map_err(|e| format!("invalid RemoteDesktop session_handle path: {e}"));
    }
    Err("RemoteDesktop.CreateSession session_handle has unexpected D-Bus type".to_owned())
}

fn parse_i32_pair_val(val: &OwnedValue) -> Option<(i32, i32)> {
    if let Ok((a, b)) = <(i32, i32)>::try_from(val.try_clone().ok()?) {
        return Some((a, b));
    }
    if let Ok((a, b)) = <(u32, u32)>::try_from(val.try_clone().ok()?) {
        return Some((i32::try_from(a).ok()?, i32::try_from(b).ok()?));
    }
    if let Ok(s) = val.downcast_ref::<Structure<'_>>() {
        let fields = s.fields();
        if fields.len() == 2 {
            let a = i32::try_from(&fields[0]).ok().or_else(|| {
                u32::try_from(&fields[0])
                    .ok()
                    .and_then(|v| i32::try_from(v).ok())
            })?;
            let b = i32::try_from(&fields[1]).ok().or_else(|| {
                u32::try_from(&fields[1])
                    .ok()
                    .and_then(|v| i32::try_from(v).ok())
            })?;
            return Some((a, b));
        }
    }
    None
}

fn parse_portal_remote_streams(
    results: &HashMap<String, OwnedValue>,
) -> Vec<PortalRemoteStreamTarget> {
    let Some(raw_streams) = results
        .get("streams")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(v).ok())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (node_id, props) in raw_streams {
        if node_id == 0 {
            tracing::warn!("ignoring invalid zero PipeWire stream_id from RemoteDesktop.Start");
            continue;
        }
        let Some((w, h)) = props
            .get("size")
            .and_then(parse_i32_pair_val)
            .filter(|&(w, h)| w > 0 && h > 0)
        else {
            tracing::warn!(
                stream_id = node_id,
                "ignoring RemoteDesktop ScreenCast stream missing valid positive size metadata"
            );
            continue;
        };
        let (width, height) = (w as u32, h as u32);
        let (origin_x, origin_y) = props
            .get("position")
            .and_then(parse_i32_pair_val)
            .unwrap_or((0, 0));
        let mapping_id = props
            .get("mapping_id")
            .or_else(|| props.get("id"))
            .and_then(|v| <&str>::try_from(v).ok())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.push(PortalRemoteStreamTarget {
            stream_id: node_id,
            mapping_id,
            origin_x,
            origin_y,
            width,
            height,
        });
    }
    out
}

fn select_portal_remote_stream<'a>(
    streams: &'a [PortalRemoteStreamTarget],
    displays: &[DisplayTargetGeometry],
    display_id: &str,
) -> Option<&'a PortalRemoteStreamTarget> {
    if streams.is_empty() {
        return None;
    }
    let target_display = displays
        .iter()
        .find(|d| d.display_id == display_id || d.connector_name == display_id);
    streams
        .iter()
        .find(|s| s.stream_id != 0 && s.mapping_id.as_deref() == Some(display_id))
        .or_else(|| {
            target_display
                .filter(|d| !d.connector_name.is_empty())
                .and_then(|d| {
                    streams.iter().find(|s| {
                        s.stream_id != 0
                            && s.mapping_id.as_deref() == Some(d.connector_name.as_str())
                    })
                })
        })
        .or_else(|| {
            target_display.and_then(|d| {
                streams.iter().find(|s| {
                    s.stream_id != 0
                        && s.origin_x == d.origin_x
                        && s.origin_y == d.origin_y
                        && s.width == d.width
                        && s.height == d.height
                })
            })
        })
        .or_else(|| {
            target_display.and_then(|d| {
                streams.iter().find(|s| {
                    s.stream_id != 0 && s.origin_x == d.origin_x && s.origin_y == d.origin_y
                })
            })
        })
        .or_else(|| {
            displays
                .iter()
                .position(|d| d.display_id == display_id)
                .and_then(|idx| streams.get(idx))
                .filter(|s| s.stream_id != 0)
        })
        .or_else(|| {
            display_id
                .strip_prefix("pico_phys_")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|idx| streams.get(idx))
                .filter(|s| s.stream_id != 0)
        })
        .or_else(|| streams.iter().find(|s| s.stream_id != 0))
}

async fn next_signal_msg(stream: &mut zbus::proxy::SignalStream<'_>) -> Option<zbus::Message> {
    use zbus::export::futures_core::Stream as _;
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}

async fn wait_cancelled(cancel_rx: &mut Option<&mut tokio::sync::watch::Receiver<bool>>) {
    match cancel_rx {
        Some(rx) => {
            if *rx.borrow() {
                return;
            }
            while rx.changed().await.is_ok() {
                if *rx.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn call_portal_request_cancellable<F, Fut>(
    conn: &zbus::Connection,
    expected_req_path: &str,
    timeout: Duration,
    mut cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
    invoke: F,
) -> Result<HashMap<String, OwnedValue>, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<OwnedObjectPath, String>>,
{
    if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err("Portal Request cancelled before invocation".to_owned());
    }

    // Single shared deadline spanning proxy setup, signal subscription, method invocation, and
    // Response wait so total blocking never doubles past `timeout`.
    let deadline = tokio::time::Instant::now() + timeout;

    let req_proxy = tokio::select! {
        res = async {
            zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
                .cache_properties(zbus::proxy::CacheProperties::No)
                .destination("org.freedesktop.portal.Desktop")
                .map_err(|e| format!("failed to build Portal Request proxy {expected_req_path}: {e}"))?
                .path(expected_req_path)
                .map_err(|e| format!("invalid Portal Request path {expected_req_path}: {e}"))?
                .interface("org.freedesktop.portal.Request")
                .map_err(|e| format!("failed to build Portal Request interface: {e}"))?
                .build()
                .await
                .map_err(|e| format!("failed to create Portal Request proxy {expected_req_path}: {e}"))
        } => res?,
        () = wait_cancelled(&mut cancel_rx) => {
            return Err(format!("Portal Request cancelled while creating proxy ({expected_req_path})"));
        }
        () = tokio::time::sleep_until(deadline) => {
            return Err(format!("timed out creating Portal Request proxy ({timeout:?}, path={expected_req_path})"));
        }
    };
    let mut pre_signals = tokio::select! {
        res = req_proxy.receive_signal("Response") => {
            res.map_err(|e| format!("failed to pre-subscribe Portal Response listener: {e}"))?
        }
        () = wait_cancelled(&mut cancel_rx) => {
            return Err(format!("Portal Request cancelled while subscribing Response ({expected_req_path})"));
        }
        () = tokio::time::sleep_until(deadline) => {
            return Err(format!("timed out subscribing Portal Response listener ({timeout:?}, path={expected_req_path})"));
        }
    };

    let actual_path = tokio::select! {
        res = invoke() => res?,
        () = wait_cancelled(&mut cancel_rx) => {
            return Err(format!("Portal Request cancelled while invoking ({expected_req_path})"));
        }
        () = tokio::time::sleep_until(deadline) => {
            return Err(format!("timed out invoking Portal Request ({timeout:?}, path={expected_req_path})"));
        }
    };

    let msg_opt = if actual_path.as_str() == expected_req_path {
        tokio::select! {
            msg = next_signal_msg(&mut pre_signals) => msg,
            () = wait_cancelled(&mut cancel_rx) => {
                return Err(format!("Portal Request cancelled while awaiting Response ({expected_req_path})"));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("timed out waiting for Portal Request Response ({timeout:?}, path={expected_req_path})"));
            }
        }
    } else {
        let alt_proxy = tokio::select! {
            res = async {
                zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .destination("org.freedesktop.portal.Desktop")
                    .map_err(|e| format!("failed to build alt Portal Request proxy: {e}"))?
                    .path(actual_path.as_str())
                    .map_err(|e| format!("invalid alt Portal Request path: {e}"))?
                    .interface("org.freedesktop.portal.Request")
                    .map_err(|e| format!("failed to build alt Portal Request interface: {e}"))?
                    .build()
                    .await
                    .map_err(|e| format!("failed to create alt Portal Request proxy: {e}"))
            } => res?,
            () = wait_cancelled(&mut cancel_rx) => {
                return Err(format!("Portal Request cancelled while creating alt proxy ({actual_path})"));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("timed out creating alt Portal Request proxy ({timeout:?}, actual={actual_path})"));
            }
        };
        let mut alt_signals = tokio::select! {
            res = alt_proxy.receive_signal("Response") => {
                res.map_err(|e| format!("failed to subscribe alt Portal Response listener: {e}"))?
            }
            () = wait_cancelled(&mut cancel_rx) => {
                return Err(format!("Portal Request cancelled while subscribing alt Response ({actual_path})"));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("timed out subscribing alt Portal Response listener ({timeout:?}, actual={actual_path})"));
            }
        };
        tokio::select! {
            msg = next_signal_msg(&mut pre_signals) => msg,
            msg = next_signal_msg(&mut alt_signals) => msg,
            () = wait_cancelled(&mut cancel_rx) => {
                return Err(format!("Portal Request cancelled while awaiting Response ({actual_path})"));
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(format!("timed out waiting for Portal Request Response ({timeout:?}, actual={actual_path})"));
            }
        }
    };

    let Some(msg) = msg_opt else {
        return Err("Portal Request signal stream ended before Response".to_owned());
    };
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("failed to decode Portal Response body: {e}"))?;
    if code != 0 {
        return Err(format!(
            "Portal Request rejected or cancelled (code={code})"
        ));
    }
    Ok(results)
}

impl DesktopInputBackend for PortalRemoteDesktopBackend {
    fn tier(&self) -> DesktopInputTier {
        match &self.transport {
            PortalTransport::Eis(_) => DesktopInputTier::PortalRemoteDesktopEis,
            PortalTransport::DbusNotify { .. } => DesktopInputTier::PortalRemoteDesktopDbus,
        }
    }

    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.update_displays(displays),
            PortalTransport::DbusNotify {
                displays: saved, ..
            } => {
                if !displays.is_empty() {
                    *saved = displays.to_vec();
                }
            }
        }
    }

    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.motion_absolute(display_id, norm_x, norm_y),
            PortalTransport::DbusNotify {
                streams, displays, ..
            } => {
                let Some(stream) = select_portal_remote_stream(streams, displays, display_id)
                else {
                    tracing::warn!(
                        display_id,
                        "skipping RemoteDesktop NotifyPointerMotionAbsolute because no valid non-zero ScreenCast stream_id is available"
                    );
                    return Err(
                        "RemoteDesktop DBus fallback has no valid non-zero ScreenCast stream_id"
                            .to_owned(),
                    );
                };
                let stream_id = stream.stream_id;
                let w = stream.width.max(1);
                let h = stream.height.max(1);
                // xdg-desktop-portal `check_position` enforces strict `0 <= x < width` and
                // `0 <= y < height`, so clamp normalized 1.0 slightly below the exclusive upper bound.
                let max_x = (f64::from(w) - 1e-3).max(0.0);
                let max_y = (f64::from(h) - 1e-3).max(0.0);
                let x = (f64::from(clamp_norm_coord(norm_x)) * f64::from(w)).clamp(0.0, max_x);
                let y = (f64::from(clamp_norm_coord(norm_y)) * f64::from(h)).clamp(0.0, max_y);
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    proxy
                        .call::<_, _, ()>(
                            "NotifyPointerMotionAbsolute",
                            &(session, opts, stream_id, x, y),
                        )
                        .await
                        .map_err(|e| format!("NotifyPointerMotionAbsolute failed: {e}"))
                })
            }
        }
    }

    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.motion_relative(dx, dy),
            PortalTransport::DbusNotify { .. } => {
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    proxy
                        .call::<_, _, ()>(
                            "NotifyPointerMotion",
                            &(session, opts, f64::from(dx), f64::from(dy)),
                        )
                        .await
                        .map_err(|e| format!("NotifyPointerMotion failed: {e}"))
                })
            }
        }
    }

    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.pointer_button(evdev_button, pressed),
            PortalTransport::DbusNotify { pressed: state, .. } => {
                state.record_button(evdev_button, pressed);
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                let st = if pressed { 1u32 } else { 0u32 };
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    proxy
                        .call::<_, _, ()>(
                            "NotifyPointerButton",
                            &(session, opts, evdev_button as i32, st),
                        )
                        .await
                        .map_err(|e| format!("NotifyPointerButton failed: {e}"))
                })
            }
        }
    }

    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.pointer_scroll(dx, dy),
            PortalTransport::DbusNotify { scroll_acc, .. } => {
                let emit_h = dx.is_finite() && dx.abs() > f32::EPSILON;
                let emit_v = dy.is_finite() && dy.abs() > f32::EPSILON;
                if !emit_h && !emit_v {
                    return Ok(());
                }
                // Portal NotifyPointerAxisDiscrete follows Wayland sign convention:
                // axis 0 = vertical (positive steps = DOWN), axis 1 = horizontal (positive = RIGHT).
                let (steps_x, steps_y) = scroll_acc.take_steps(
                    if emit_h { f64::from(dx) } else { 0.0 },
                    if emit_v { -f64::from(dy) } else { 0.0 },
                );
                if steps_x == 0 && steps_y == 0 {
                    return Ok(());
                }
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    if steps_y != 0 {
                        let opts: HashMap<&str, Value<'_>> = HashMap::new();
                        proxy
                            .call::<_, _, ()>(
                                "NotifyPointerAxisDiscrete",
                                &(session.clone(), opts, PORTAL_AXIS_VERTICAL, steps_y),
                            )
                            .await
                            .map_err(|e| format!("NotifyPointerAxisDiscrete(V) failed: {e}"))?;
                    }
                    if steps_x != 0 {
                        let opts: HashMap<&str, Value<'_>> = HashMap::new();
                        proxy
                            .call::<_, _, ()>(
                                "NotifyPointerAxisDiscrete",
                                &(session, opts, PORTAL_AXIS_HORIZONTAL, steps_x),
                            )
                            .await
                            .map_err(|e| format!("NotifyPointerAxisDiscrete(H) failed: {e}"))?;
                    }
                    Ok(())
                })
            }
        }
    }

    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.key(evdev_key, pressed),
            PortalTransport::DbusNotify { pressed: state, .. } => {
                let _ = state.record_key(evdev_key, pressed);
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                let st = if pressed { 1u32 } else { 0u32 };
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    proxy
                        .call::<_, _, ()>(
                            "NotifyKeyboardKeycode",
                            &(session, opts, i32::from(evdev_key), st),
                        )
                        .await
                        .map_err(|e| format!("NotifyKeyboardKeycode failed: {e}"))
                })
            }
        }
    }

    fn release_all(&mut self) -> Result<(), String> {
        match &mut self.transport {
            PortalTransport::Eis(ei) => ei.release_all(),
            PortalTransport::DbusNotify {
                pressed: state,
                scroll_acc,
                ..
            } => {
                scroll_acc.reset();
                let (buttons, keys) = state.take_all_pressed();
                if buttons.is_empty() && keys.is_empty() {
                    return Ok(());
                }
                let conn = &self.conn;
                let session: ObjectPath<'_> = self.session_handle.as_ref();
                self.rt.block_on(async {
                    let proxy = build_rd_proxy_async(conn).await?;
                    for btn in buttons {
                        let opts: HashMap<&str, Value<'_>> = HashMap::new();
                        let _ = proxy
                            .call::<_, _, ()>(
                                "NotifyPointerButton",
                                &(session.clone(), opts, btn as i32, 0u32),
                            )
                            .await;
                    }
                    for k in keys {
                        let opts: HashMap<&str, Value<'_>> = HashMap::new();
                        let _ = proxy
                            .call::<_, _, ()>(
                                "NotifyKeyboardKeycode",
                                &(session.clone(), opts, i32::from(k), 0u32),
                            )
                            .await;
                    }
                    Ok(())
                })
            }
        }
    }
}

impl Drop for PortalRemoteDesktopBackend {
    fn drop(&mut self) {
        let _ = self.release_all();
        self.rt
            .block_on(close_portal_session_async(&self.conn, &self.session_handle));
    }
}

// =============================================================================
// Tier 3: Linux `/dev/uinput` virtual HID fallback (`libc::ioctl`, zero crates)
// =============================================================================

/// Linux `struct input_id` (`<linux/input.h>`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UinputInputId {
    pub bustype: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

/// Linux `struct uinput_setup` (`<linux/uinput.h>`, 92 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UinputSetup {
    pub id: UinputInputId,
    pub name: [u8; 80],
    pub ff_effects_max: u32,
}

/// Linux `struct input_absinfo` (`<linux/input.h>`, 24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UinputAbsInfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}

/// Linux `struct uinput_abs_setup` (`<linux/uinput.h>`, 28 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UinputAbsSetup {
    pub code: u16,
    pub _pad: u16,
    pub absinfo: UinputAbsInfo,
}

// ioctl numbers matching `<linux/uinput.h>` on Linux x86_64 / aarch64.
pub const UI_DEV_CREATE: libc::Ioctl = 0x5501;
pub const UI_DEV_DESTROY: libc::Ioctl = 0x5502;
pub const UI_DEV_SETUP: libc::Ioctl = 0x405c_5503;
pub const UI_ABS_SETUP: libc::Ioctl = 0x401c_5504;
pub const UI_SET_EVBIT: libc::Ioctl = 0x4004_5564;
pub const UI_SET_KEYBIT: libc::Ioctl = 0x4004_5565;
pub const UI_SET_RELBIT: libc::Ioctl = 0x4004_5566;
pub const UI_SET_ABSBIT: libc::Ioctl = 0x4004_5567;
pub const UI_SET_PROPBIT: libc::Ioctl = 0x4004_556e;
/// `UI_GET_SYSNAME(64)` (`_IOC(_IOC_READ, 'U', 44, 64)`).
pub const UI_GET_SYSNAME_64: libc::Ioctl = 0x8040_552c;

/// USB/Virtual vendor ID assigned to `pico-rs`'s own `/dev/uinput` virtual input device.
pub const SELF_UINPUT_VENDOR: u16 = 0x2d40;
/// USB/Virtual product ID assigned to `pico-rs`'s own `/dev/uinput` virtual input device.
pub const SELF_UINPUT_PRODUCT: u16 = 0x0001;
/// Device name assigned to `pico-rs`'s own `/dev/uinput` virtual input device.
pub const SELF_UINPUT_NAME: &str = "pico-rs virtual input";

fn self_uinput_inodes() -> &'static Mutex<BTreeSet<(u64, u64)>> {
    static REGISTRY: OnceLock<Mutex<BTreeSet<(u64, u64)>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Register a `(st_dev, st_ino)` pair belonging to a `/dev/input/event*` node created by this
/// process's own `/dev/uinput` injector so `evdev` capture strictly excludes it.
pub fn register_self_uinput_inode(st_dev: u64, st_ino: u64) {
    if st_ino == 0 {
        return;
    }
    if let Ok(mut guard) = self_uinput_inodes().lock() {
        guard.insert((st_dev, st_ino));
    }
}

/// Unregister a previously registered self `/dev/uinput` `(st_dev, st_ino)` pair on device destroy.
pub fn unregister_self_uinput_inode(st_dev: u64, st_ino: u64) {
    if let Ok(mut guard) = self_uinput_inodes().lock() {
        guard.remove(&(st_dev, st_ino));
    }
}

/// Snapshot all currently registered self `/dev/uinput` `(st_dev, st_ino)` device nodes.
pub fn snapshot_self_uinput_inodes() -> BTreeSet<(u64, u64)> {
    self_uinput_inodes()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

fn resolve_uinput_event_node_inode(fd: std::os::fd::RawFd) -> Option<(u64, u64)> {
    let mut buf = [0u8; 64];
    // SAFETY: `fd` is an open created `/dev/uinput` descriptor and `buf` is 64 writable bytes
    // matching `UI_GET_SYSNAME(64)`.
    let rc = unsafe { libc::ioctl(fd, UI_GET_SYSNAME_64, buf.as_mut_ptr()) };
    if rc < 0 {
        return None;
    }
    let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let sysname = std::str::from_utf8(&buf[..nul_pos]).ok()?.trim();
    if sysname.is_empty() || sysname.contains('/') || sysname.contains("..") {
        return None;
    }
    let sys_dir = std::path::Path::new("/sys/devices/virtual/input").join(sysname);
    let entries = std::fs::read_dir(&sys_dir).ok()?;
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if !name_str.starts_with("event") {
            continue;
        }
        let dev_path = format!("/dev/input/{name_str}");
        let Ok(c_path) = CString::new(dev_path) else {
            continue;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `c_path` is NUL-terminated and `st` is valid writable `libc::stat`.
        if unsafe { libc::stat(c_path.as_ptr(), &raw mut st) } == 0 && st.st_ino != 0 {
            return Some((st.st_dev, st.st_ino));
        }
    }
    None
}

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0x00;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const INPUT_PROP_DIRECT: libc::c_int = 0x01;
const BUS_VIRTUAL: u16 = 0x06;

/// Tier 3 backend using Linux `/dev/uinput` virtual absolute pointer + keyboard.
pub struct UinputDesktopInputBackend {
    fd: OwnedFd,
    displays: Vec<DisplayTargetGeometry>,
    pressed: PressedInputState,
    scroll_acc: ScrollDetentAccumulator,
    created: bool,
    registered_inode: Option<(u64, u64)>,
}

impl UinputDesktopInputBackend {
    /// Open `/dev/uinput` and register a virtual absolute pointer + wheel + keyboard device.
    pub fn open_default() -> Result<Self, String> {
        Self::open_path("/dev/uinput")
    }

    pub fn open_path(path: &str) -> Result<Self, String> {
        let c_path = CString::new(path).map_err(|_| "invalid uinput path".to_owned())?;
        // SAFETY: `c_path.as_ptr()` is a valid NUL-terminated C string and the flags request a
        // standard non-blocking write-only close-on-exec file descriptor.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(format!(
                "failed to open {path}: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `raw_fd >= 0` is a freshly opened uinput file descriptor owned exclusively here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let set_bit = |req: libc::Ioctl, bit: libc::c_int| -> Result<(), String> {
            // SAFETY: `fd` is a valid open uinput descriptor and `UI_SET_*BIT` ioctls accept a
            // single `c_int` capability bit argument per `<linux/uinput.h>`.
            let rc = unsafe { libc::ioctl(fd.as_raw_fd(), req, bit) };
            if rc < 0 {
                Err(format!(
                    "uinput ioctl({req:#x}, {bit}) failed: {}",
                    std::io::Error::last_os_error()
                ))
            } else {
                Ok(())
            }
        };

        set_bit(UI_SET_EVBIT, libc::c_int::from(EV_SYN))?;
        set_bit(UI_SET_EVBIT, libc::c_int::from(EV_KEY))?;
        set_bit(UI_SET_EVBIT, libc::c_int::from(EV_REL))?;
        set_bit(UI_SET_EVBIT, libc::c_int::from(EV_ABS))?;
        set_bit(UI_SET_PROPBIT, INPUT_PROP_DIRECT)?;

        for rel in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL] {
            set_bit(UI_SET_RELBIT, libc::c_int::from(rel))?;
        }

        for abs in [ABS_X, ABS_Y] {
            set_bit(UI_SET_ABSBIT, libc::c_int::from(abs))?;
            let abs_setup = UinputAbsSetup {
                code: abs,
                _pad: 0,
                absinfo: UinputAbsInfo {
                    value: 0,
                    minimum: 0,
                    maximum: VIRTUAL_ABS_EXTENT as i32,
                    fuzz: 0,
                    flat: 0,
                    resolution: 0,
                },
            };
            // SAFETY: `&raw const abs_setup` points to a fully initialized `#[repr(C)]`
            // `uinput_abs_setup` struct matching `<linux/uinput.h>` for `UI_ABS_SETUP`.
            let rc = unsafe { libc::ioctl(fd.as_raw_fd(), UI_ABS_SETUP, &raw const abs_setup) };
            if rc < 0 {
                return Err(format!(
                    "uinput UI_ABS_SETUP({abs}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }

        // Standard mouse buttons BTN_LEFT (0x110) ..= BTN_EXTRA (0x114)
        for btn in 0x110..=0x114 {
            set_bit(UI_SET_KEYBIT, btn)?;
        }
        // Standard keyboard keys 1..=248
        for key in 1..=248 {
            set_bit(UI_SET_KEYBIT, key)?;
        }

        let mut name = [0u8; 80];
        let label = SELF_UINPUT_NAME.as_bytes();
        name[..label.len()].copy_from_slice(label);
        let setup = UinputSetup {
            id: UinputInputId {
                bustype: BUS_VIRTUAL,
                vendor: SELF_UINPUT_VENDOR,
                product: SELF_UINPUT_PRODUCT,
                version: 1,
            },
            name,
            ff_effects_max: 0,
        };
        // SAFETY: `&raw const setup` points to a fully initialized `#[repr(C)]` `uinput_setup`
        // struct matching `<linux/uinput.h>` for `UI_DEV_SETUP`.
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), UI_DEV_SETUP, &raw const setup) };
        if rc < 0 {
            return Err(format!(
                "uinput UI_DEV_SETUP failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `fd` is a valid configured uinput descriptor; `UI_DEV_CREATE` takes no argument.
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), UI_DEV_CREATE) };
        if rc < 0 {
            return Err(format!(
                "uinput UI_DEV_CREATE failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let registered_inode = resolve_uinput_event_node_inode(fd.as_raw_fd());
        if let Some((st_dev, st_ino)) = registered_inode {
            register_self_uinput_inode(st_dev, st_ino);
        }

        tracing::info!(
            registered_inode = ?registered_inode,
            "initialized Tier 3 /dev/uinput virtual HID backend"
        );
        Ok(Self {
            fd,
            displays: Vec::new(),
            pressed: PressedInputState::default(),
            scroll_acc: ScrollDetentAccumulator::default(),
            created: true,
            registered_inode,
        })
    }

    fn emit_events(&self, events: &[(u16, u16, i32)]) -> Result<(), String> {
        let mut raw_events = Vec::with_capacity(events.len() + 1);
        for &(type_, code, value) in events {
            raw_events.push(libc::input_event {
                time: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
                type_,
                code,
                value,
            });
        }
        raw_events.push(libc::input_event {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });

        let byte_len = std::mem::size_of_val(raw_events.as_slice());
        // SAFETY: `raw_events` is a contiguous initialized slice of `#[repr(C)]` `libc::input_event`
        // values of exact size `byte_len`, written to the open uinput descriptor `self.fd`.
        let rc = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                raw_events.as_ptr().cast::<libc::c_void>(),
                byte_len,
            )
        };
        if rc < 0 || (rc as usize) != byte_len {
            return Err(format!(
                "uinput write failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

impl DesktopInputBackend for UinputDesktopInputBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::Uinput
    }

    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        if !displays.is_empty() {
            self.displays = displays.to_vec();
        }
    }

    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        let (gx, gy) = map_display_norm_to_bounding_box(&self.displays, display_id, norm_x, norm_y);
        let ax = map_norm_to_u32_extent(gx as f32, VIRTUAL_ABS_EXTENT) as i32;
        let ay = map_norm_to_u32_extent(gy as f32, VIRTUAL_ABS_EXTENT) as i32;
        self.emit_events(&[(EV_ABS, ABS_X, ax), (EV_ABS, ABS_Y, ay)])
    }

    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        let ix = dx.round() as i32;
        let iy = dy.round() as i32;
        if ix == 0 && iy == 0 {
            return Ok(());
        }
        self.emit_events(&[(EV_REL, REL_X, ix), (EV_REL, REL_Y, iy)])
    }

    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.pressed.record_button(evdev_button, pressed);
        let code = u16::try_from(evdev_button).map_err(|_| "evdev button out of u16".to_owned())?;
        self.emit_events(&[(EV_KEY, code, i32::from(pressed))])
    }

    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        // Linux uinput REL_WHEEL positive = scroll UP (matches PICO positive convention).
        let (vx, vy) = self.scroll_acc.take_steps(
            if dx.is_finite() { f64::from(dx) } else { 0.0 },
            if dy.is_finite() { f64::from(dy) } else { 0.0 },
        );
        let mut batch = Vec::with_capacity(2);
        if vy != 0 {
            batch.push((EV_REL, REL_WHEEL, vy));
        }
        if vx != 0 {
            batch.push((EV_REL, REL_HWHEEL, vx));
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.emit_events(&batch)
    }

    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        let _ = self.pressed.record_key(evdev_key, pressed);
        self.emit_events(&[(EV_KEY, evdev_key, i32::from(pressed))])
    }

    fn release_all(&mut self) -> Result<(), String> {
        self.scroll_acc.reset();
        let (buttons, keys) = self.pressed.take_all_pressed();
        if buttons.is_empty() && keys.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(buttons.len() + keys.len());
        for btn in buttons {
            if let Ok(code) = u16::try_from(btn) {
                batch.push((EV_KEY, code, 0));
            }
        }
        for k in keys {
            batch.push((EV_KEY, k, 0));
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.emit_events(&batch)
    }
}

impl Drop for UinputDesktopInputBackend {
    fn drop(&mut self) {
        let _ = self.release_all();
        if let Some((st_dev, st_ino)) = self.registered_inode.take() {
            unregister_self_uinput_inode(st_dev, st_ino);
        }
        if self.created {
            // SAFETY: `self.fd` is a valid created uinput descriptor; `UI_DEV_DESTROY` takes no argument.
            let _ = unsafe { libc::ioctl(self.fd.as_raw_fd(), UI_DEV_DESTROY) };
            self.created = false;
        }
    }
}

// =============================================================================
// Auto-selecting non-blocking worker facade (`DesktopInputInjector`)
// =============================================================================

fn open_best_system_backend(
    portal_restore_token: &mut Option<String>,
    cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<Box<dyn DesktopInputBackend>, String> {
    let mut errors = Vec::new();

    match WaylandVirtualInputBackend::connect_env() {
        Ok(wl) => return Ok(Box::new(wl)),
        Err(err) => {
            tracing::trace!(reason = %err, "Tier 1 Wayland virtual input unavailable");
            errors.push(format!("Tier1(Wayland): {err}"));
        }
    }

    match PortalRemoteDesktopBackend::connect_with_cancel(
        portal_restore_token.as_deref(),
        cancel_rx,
    ) {
        Ok(portal) => {
            if let Some(tok) = portal.restore_token()
                && !tok.is_empty()
            {
                *portal_restore_token = Some(tok.to_owned());
            }
            return Ok(Box::new(portal));
        }
        Err(err) => {
            tracing::trace!(reason = %err, "Tier 2 RemoteDesktop Portal unavailable");
            errors.push(format!("Tier2(Portal): {err}"));
        }
    }

    match UinputDesktopInputBackend::open_default() {
        Ok(uinput) => return Ok(Box::new(uinput)),
        Err(err) => {
            tracing::trace!(reason = %err, "Tier 3 /dev/uinput unavailable");
            errors.push(format!("Tier3(uinput): {err}"));
        }
    }

    Err(errors.join("; "))
}

enum WorkerBackendSlot {
    LazyAuto {
        backend: Option<Box<dyn DesktopInputBackend>>,
        last_failed_at: Option<Instant>,
        portal_restore_token: Option<String>,
        cancel_rx: tokio::sync::watch::Receiver<bool>,
    },
    Fixed(Box<dyn DesktopInputBackend>),
}

impl WorkerBackendSlot {
    fn get_or_open(&mut self) -> Option<&mut (dyn DesktopInputBackend + 'static)> {
        match self {
            Self::Fixed(b) => Some(&mut **b),
            Self::LazyAuto {
                backend,
                last_failed_at,
                portal_restore_token,
                cancel_rx,
            } => {
                if backend.is_none() {
                    if *cancel_rx.borrow() {
                        return None;
                    }
                    if let Some(prev) = *last_failed_at
                        && prev.elapsed() < Duration::from_secs(5)
                    {
                        return None;
                    }
                    match open_best_system_backend(portal_restore_token, Some(cancel_rx.clone())) {
                        Ok(opened) => {
                            tracing::info!(
                                tier = ?opened.tier(),
                                "activated desktop input injection backend"
                            );
                            *backend = Some(opened);
                            *last_failed_at = None;
                        }
                        Err(err) => {
                            tracing::warn!(
                                "no desktop input injection backend available; retry in 5s"
                            );
                            tracing::trace!(detail = %err, "desktop input backend probe details");
                            *last_failed_at = Some(Instant::now());
                            return None;
                        }
                    }
                }
                backend.as_deref_mut()
            }
        }
    }

    fn get_open_only(&mut self) -> Option<&mut (dyn DesktopInputBackend + 'static)> {
        match self {
            Self::Fixed(b) => Some(&mut **b),
            Self::LazyAuto { backend, .. } => backend.as_deref_mut(),
        }
    }
}

struct QueuedInputCommand {
    cmd: DesktopInputCommand,
    enqueued_at: Instant,
}

enum PendingMotion {
    Absolute {
        display_id: String,
        norm_x: f32,
        norm_y: f32,
        enqueued_at: Instant,
    },
    Relative {
        dx: f32,
        dy: f32,
        enqueued_at: Instant,
    },
}

impl PendingMotion {
    fn into_queued(self) -> QueuedInputCommand {
        match self {
            Self::Absolute {
                display_id,
                norm_x,
                norm_y,
                enqueued_at,
            } => QueuedInputCommand {
                cmd: DesktopInputCommand::MotionAbsolute {
                    display_id,
                    norm_x,
                    norm_y,
                },
                enqueued_at,
            },
            Self::Relative {
                dx,
                dy,
                enqueued_at,
            } => QueuedInputCommand {
                cmd: DesktopInputCommand::MotionRelative { dx, dy },
                enqueued_at,
            },
        }
    }
}

#[derive(Default)]
struct InputQueueState {
    pending_motion: Option<PendingMotion>,
    critical: VecDeque<QueuedInputCommand>,
    shutdown: bool,
}

struct InputWorkerQueue {
    state: Mutex<InputQueueState>,
    condvar: Condvar,
}

impl InputWorkerQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(InputQueueState::default()),
            condvar: Condvar::new(),
        }
    }

    fn push(&self, cmd: DesktopInputCommand, droppable: bool) {
        let now = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return;
        }
        if droppable {
            match cmd {
                DesktopInputCommand::MotionAbsolute {
                    display_id,
                    norm_x,
                    norm_y,
                } => {
                    guard.pending_motion = Some(PendingMotion::Absolute {
                        display_id,
                        norm_x,
                        norm_y,
                        enqueued_at: now,
                    });
                }
                DesktopInputCommand::MotionRelative { dx, dy } => match &mut guard.pending_motion {
                    Some(PendingMotion::Relative {
                        dx: acc_x,
                        dy: acc_y,
                        enqueued_at,
                    }) => {
                        *acc_x += dx;
                        *acc_y += dy;
                        *enqueued_at = now;
                    }
                    Some(PendingMotion::Absolute { .. }) => {
                        // Preserve exact ordering of "absolute move followed by relative delta"
                        // by flushing the pending absolute move into the ordered queue first.
                        if let Some(abs_motion) = guard.pending_motion.take() {
                            guard.critical.push_back(abs_motion.into_queued());
                        }
                        guard.pending_motion = Some(PendingMotion::Relative {
                            dx,
                            dy,
                            enqueued_at: now,
                        });
                    }
                    None => {
                        guard.pending_motion = Some(PendingMotion::Relative {
                            dx,
                            dy,
                            enqueued_at: now,
                        });
                    }
                },
                other => {
                    guard.critical.push_back(QueuedInputCommand {
                        cmd: other,
                        enqueued_at: now,
                    });
                }
            }
        } else {
            match &cmd {
                DesktopInputCommand::PointerButton { .. }
                | DesktopInputCommand::PointerScroll { .. }
                | DesktopInputCommand::Key { .. }
                | DesktopInputCommand::UpdateDisplays(_) => {
                    // Flush any queued motion ahead of clicks, scroll, keys, or display layout
                    // updates so geometry and cursor position stay strictly ordered.
                    if let Some(motion) = guard.pending_motion.take() {
                        guard.critical.push_back(motion.into_queued());
                    }
                }
                DesktopInputCommand::ReleaseAll | DesktopInputCommand::Shutdown => {
                    guard.pending_motion = None;
                }
                DesktopInputCommand::MotionAbsolute { .. }
                | DesktopInputCommand::MotionRelative { .. } => {
                    guard.pending_motion = None;
                }
            }
            guard.critical.push_back(QueuedInputCommand {
                cmd,
                enqueued_at: now,
            });
        }
        self.condvar.notify_one();
    }

    fn request_shutdown(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_motion = None;
        guard.shutdown = true;
        self.condvar.notify_all();
    }

    fn pop_next(&self) -> Option<QueuedInputCommand> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = guard.critical.pop_front() {
                return Some(item);
            }
            if let Some(motion) = guard.pending_motion.take() {
                return Some(motion.into_queued());
            }
            if guard.shutdown {
                return None;
            }
            guard = self.condvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Returns `true` when an event that initiates a press, scroll, or motion has aged past
/// `stale_max_age` (e.g. while blocked waiting on an interactive Portal dialog). Releases,
/// `ReleaseAll`, display layout updates, and `Shutdown` are NEVER considered stale.
fn is_stale_input_command(
    cmd: &DesktopInputCommand,
    enqueued_at: Instant,
    max_age: Duration,
) -> bool {
    let droppable_when_stale = matches!(
        cmd,
        DesktopInputCommand::MotionAbsolute { .. }
            | DesktopInputCommand::MotionRelative { .. }
            | DesktopInputCommand::PointerScroll { .. }
            | DesktopInputCommand::PointerButton { pressed: true, .. }
            | DesktopInputCommand::Key { pressed: true, .. }
    );
    droppable_when_stale && enqueued_at.elapsed() > max_age
}

fn run_input_worker(
    mut slot: WorkerBackendSlot,
    queue: Arc<InputWorkerQueue>,
    stale_max_age: Duration,
) {
    let mut cached_displays: Vec<DisplayTargetGeometry> = Vec::new();
    while let Some(QueuedInputCommand { cmd, enqueued_at }) = queue.pop_next() {
        if is_stale_input_command(&cmd, enqueued_at, stale_max_age) {
            tracing::trace!(
                age_ms = enqueued_at.elapsed().as_millis() as u64,
                "discarding stale queued desktop input press/motion event"
            );
            continue;
        }
        match cmd {
            DesktopInputCommand::Shutdown => {
                if let Some(backend) = slot.get_open_only() {
                    let _ = backend.release_all();
                }
                return;
            }
            DesktopInputCommand::UpdateDisplays(displays) => {
                cached_displays = displays;
                if let Some(backend) = slot.get_open_only() {
                    backend.update_displays(&cached_displays);
                }
            }
            DesktopInputCommand::ReleaseAll => {
                if let Some(backend) = slot.get_open_only()
                    && let Err(err) = backend.release_all()
                {
                    tracing::warn!("failed to release pressed desktop input state");
                    tracing::trace!(detail = %err, "release_all backend error");
                }
            }
            DesktopInputCommand::MotionAbsolute {
                display_id,
                norm_x,
                norm_y,
            } => {
                if let Some(backend) = slot.get_or_open() {
                    if enqueued_at.elapsed() > stale_max_age {
                        tracing::trace!(
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale MotionAbsolute after backend open"
                        );
                        continue;
                    }
                    if !cached_displays.is_empty() {
                        backend.update_displays(&cached_displays);
                    }
                    if let Err(err) = backend.motion_absolute(&display_id, norm_x, norm_y) {
                        tracing::trace!(detail = %err, "motion_absolute injection failed");
                    }
                }
            }
            DesktopInputCommand::MotionRelative { dx, dy } => {
                if let Some(backend) = slot.get_or_open() {
                    if enqueued_at.elapsed() > stale_max_age {
                        tracing::trace!(
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale MotionRelative after backend open"
                        );
                        continue;
                    }
                    if let Err(err) = backend.motion_relative(dx, dy) {
                        tracing::trace!(detail = %err, "motion_relative injection failed");
                    }
                }
            }
            DesktopInputCommand::PointerButton {
                evdev_button,
                pressed,
            } => {
                if let Some(backend) = slot.get_or_open() {
                    if pressed && enqueued_at.elapsed() > stale_max_age {
                        tracing::trace!(
                            evdev_button,
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale PointerButton press after backend open"
                        );
                        continue;
                    }
                    if let Err(err) = backend.pointer_button(evdev_button, pressed) {
                        tracing::trace!(
                            evdev_button,
                            pressed,
                            detail = %err,
                            "pointer_button injection failed"
                        );
                    }
                }
            }
            DesktopInputCommand::PointerScroll { dx, dy } => {
                if let Some(backend) = slot.get_or_open() {
                    if enqueued_at.elapsed() > stale_max_age {
                        tracing::trace!(
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale PointerScroll after backend open"
                        );
                        continue;
                    }
                    if let Err(err) = backend.pointer_scroll(dx, dy) {
                        tracing::trace!(dx, dy, detail = %err, "pointer_scroll injection failed");
                    }
                }
            }
            DesktopInputCommand::Key { evdev_key, pressed } => {
                if let Some(backend) = slot.get_or_open() {
                    if pressed && enqueued_at.elapsed() > stale_max_age {
                        tracing::trace!(
                            evdev_key,
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale Key press after backend open"
                        );
                        continue;
                    }
                    if let Err(err) = backend.key(evdev_key, pressed) {
                        tracing::trace!(evdev_key, pressed, detail = %err, "key injection failed");
                    }
                }
            }
        }
    }
    if let Some(backend) = slot.get_open_only() {
        let _ = backend.release_all();
    }
}

/// Non-blocking handle owned by `DaemonCore` that translates headset wire events into
/// `DesktopInputCommand`s and dispatches them to the dedicated input worker thread.
pub struct DesktopInputInjector {
    queue: Option<Arc<InputWorkerQueue>>,
    portal_cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
    worker: Option<JoinHandle<()>>,
    last_display_id: String,
}

impl DesktopInputInjector {
    /// Production constructor: spawns the worker thread lazily without opening any host input
    /// device until the first authorized desktop input event arrives.
    pub fn new_lazy() -> Self {
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        Self::spawn_with_init(Some(cancel_tx), DEFAULT_STALE_INPUT_AGE, move || {
            WorkerBackendSlot::LazyAuto {
                backend: None,
                last_failed_at: None,
                portal_restore_token: None,
                cancel_rx,
            }
        })
    }

    /// Construct with an explicit `Send` backend (for isolated unit/integration testing).
    pub fn with_backend(backend: Box<dyn DesktopInputBackend + Send>) -> Self {
        Self::with_backend_and_stale_timeout(backend, DEFAULT_STALE_INPUT_AGE)
    }

    /// Construct with an explicit `Send` backend and custom stale-press expiry threshold
    /// (used by deterministic tests simulating slow interactive Portal prompts).
    pub fn with_backend_and_stale_timeout(
        backend: Box<dyn DesktopInputBackend + Send>,
        stale_max_age: Duration,
    ) -> Self {
        Self::spawn_with_init(None, stale_max_age, move || {
            WorkerBackendSlot::Fixed(backend)
        })
    }

    /// Construct a no-op injector that discards all commands without spawning a thread.
    pub fn disabled() -> Self {
        Self {
            queue: None,
            portal_cancel_tx: None,
            worker: None,
            last_display_id: String::new(),
        }
    }

    fn spawn_with_init<F>(
        portal_cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
        stale_max_age: Duration,
        init_slot: F,
    ) -> Self
    where
        F: FnOnce() -> WorkerBackendSlot + Send + 'static,
    {
        let queue = Arc::new(InputWorkerQueue::new());
        let worker_queue = Arc::clone(&queue);
        let worker = thread::Builder::new()
            .name("pico-desktop-input".to_owned())
            .spawn(move || {
                let slot = init_slot();
                run_input_worker(slot, worker_queue, stale_max_age);
            })
            .ok();
        let active_queue = worker.as_ref().map(|_| queue);
        Self {
            queue: active_queue,
            portal_cancel_tx,
            worker,
            last_display_id: String::new(),
        }
    }

    fn send_cmd(&self, cmd: DesktopInputCommand, droppable: bool) {
        let Some(queue) = &self.queue else {
            return;
        };
        queue.push(cmd, droppable);
    }

    pub fn update_displays(&mut self, displays: Vec<DisplayTargetGeometry>) {
        if self.last_display_id.is_empty()
            && let Some(first) = displays.first()
        {
            self.last_display_id = first.display_id.clone();
        }
        self.send_cmd(DesktopInputCommand::UpdateDisplays(displays), false);
    }

    /// Position the host pointer at a normalized coordinate on the target display (non-droppable).
    /// Also wakes compositors (such as `niri` with `cursor { hide-when-typing }`) out of
    /// `PointerVisibility::Disabled` back into `Visible` with refreshed hover focus.
    pub fn warp_pointer_absolute(&mut self, display_id: &str, norm_x: f32, norm_y: f32) {
        let trimmed = display_id.trim();
        let target_id = if !trimmed.is_empty() {
            self.last_display_id = trimmed.to_owned();
            trimmed.to_owned()
        } else {
            self.last_display_id.clone()
        };
        self.send_cmd(
            DesktopInputCommand::MotionAbsolute {
                display_id: target_id,
                norm_x: clamp_norm_coord(norm_x),
                norm_y: clamp_norm_coord(norm_y),
            },
            false,
        );
    }

    /// Emit a zero-displacement relative pointer motion frame (non-droppable) to wake compositor
    /// pointer visibility when `hide-when-typing` has hidden/disabled the pointer without shifting
    /// its logical position.
    pub fn nudge_pointer_visibility(&self) {
        self.send_cmd(
            DesktopInputCommand::MotionRelative { dx: 0.0, dy: 0.0 },
            false,
        );
    }

    /// Translate and enqueue a headset `MotionEvent` (ray hover, touch down/up, drag, scroll).
    pub fn handle_motion_event(&mut self, ev: &MotionEvent) {
        let display_id = if !ev.display_id.trim().is_empty() {
            let trimmed = ev.display_id.trim().to_owned();
            self.last_display_id = trimmed.clone();
            trimmed
        } else {
            self.last_display_id.clone()
        };

        let nx = clamp_norm_coord(ev.norm_x);
        let ny = clamp_norm_coord(ev.norm_y);

        match ev.action {
            MOTION_ACTION_HOVER_MOVE | MOTION_ACTION_MOVE | MOTION_ACTION_HOVER_ENTER => {
                self.send_cmd(
                    DesktopInputCommand::MotionAbsolute {
                        display_id,
                        norm_x: nx,
                        norm_y: ny,
                    },
                    true,
                );
            }
            MOTION_ACTION_DOWN | MOTION_ACTION_BUTTON_PRESS => {
                self.send_cmd(
                    DesktopInputCommand::MotionAbsolute {
                        display_id,
                        norm_x: nx,
                        norm_y: ny,
                    },
                    false,
                );
                self.send_cmd(
                    DesktopInputCommand::PointerButton {
                        evdev_button: BTN_LEFT,
                        pressed: true,
                    },
                    false,
                );
            }
            MOTION_ACTION_UP | MOTION_ACTION_CANCEL | MOTION_ACTION_BUTTON_RELEASE => {
                self.send_cmd(
                    DesktopInputCommand::MotionAbsolute {
                        display_id,
                        norm_x: nx,
                        norm_y: ny,
                    },
                    false,
                );
                self.send_cmd(
                    DesktopInputCommand::PointerButton {
                        evdev_button: BTN_LEFT,
                        pressed: false,
                    },
                    false,
                );
            }
            MOTION_ACTION_SCROLL => {
                self.send_cmd(
                    DesktopInputCommand::MotionAbsolute {
                        display_id,
                        norm_x: nx,
                        norm_y: ny,
                    },
                    true,
                );
                if ev.axis_value != 0 {
                    let delta = normalize_motion_scroll_detents(ev.axis_value);
                    let (dx, dy) = if ev.axis_type == MOTION_AXIS_HSCROLL {
                        (delta, 0.0)
                    } else {
                        (0.0, delta)
                    };
                    self.send_cmd(DesktopInputCommand::PointerScroll { dx, dy }, false);
                }
            }
            MOTION_ACTION_HOVER_EXIT => {
                tracing::trace!(
                    display_id = %display_id,
                    "ray pointer exited display bounds; releasing all pressed desktop virtual inputs"
                );
                self.release_all_pressed();
            }
            other => {
                tracing::trace!(
                    display_id = %display_id,
                    action = other,
                    x = nx,
                    y = ny,
                    "ignoring unrecognized MotionEvent action"
                );
            }
        }
    }

    /// Handle a headset `XRShellInputButtonEvent` without injecting desktop virtual pointer clicks.
    ///
    /// Per `S09_desktop.pcapng`, `source_type = 99` indicates whether the headset ray is inside
    /// the desktop display region (`active = true` enter, `false` leave), and `source_type = 2`
    /// carries controller shell button metadata (`button_id`). Actual desktop clicks arrive via
    /// `MotionEvent` and `InputDeviceEvent`. Leaving the display region releases all pressed
    /// virtual pointer/keyboard state to prevent compositor click-grab deadlocks.
    pub fn handle_shell_button_event(&mut self, ev: &XrShellInputButtonEvent) {
        if ev.source_type == XR_SHELL_SOURCE_DISPLAY_REGION && !ev.active {
            tracing::trace!(
                sample_time_ms = ev.sample_time_ms,
                source_type = ev.source_type,
                button_id = ev.button_id,
                "headset ray left desktop display region; releasing all pressed desktop virtual inputs"
            );
            self.release_all_pressed();
        } else {
            tracing::trace!(
                sample_time_ms = ev.sample_time_ms,
                source_type = ev.source_type,
                button_id = ev.button_id,
                active = ev.active,
                "ignoring non-click XRShellInputButtonEvent"
            );
        }
    }

    /// Translate and enqueue an `HMD -> PC` `InputDeviceEvent` (keyboard, mouse, wheel, reset).
    pub fn handle_input_device_event(&mut self, ev: &InputDeviceEvent) {
        let Some(dev_type) = ev.device_type_enum() else {
            tracing::trace!(
                device_type = ev.device_type,
                keycode = ev.keycode,
                "ignoring InputDeviceEvent with unknown device_type"
            );
            return;
        };

        match dev_type {
            InputDeviceType::KeyboardReset => {
                self.release_all_pressed();
            }
            InputDeviceType::Mouse => match ev.keycode {
                MOUSE_MOVE_KEYCODE => {
                    let abs_pt = ev.absolute.as_ref().filter(|pt| {
                        pt.x.is_finite() && pt.y.is_finite() && (pt.x != 0.0 || pt.y != 0.0)
                    });
                    let rel_pt = ev.relative.as_ref().filter(|pt| {
                        pt.x.is_finite() && pt.y.is_finite() && (pt.x != 0.0 || pt.y != 0.0)
                    });
                    if let Some(pt) = abs_pt
                        && !self.last_display_id.is_empty()
                    {
                        self.send_cmd(
                            DesktopInputCommand::MotionAbsolute {
                                display_id: self.last_display_id.clone(),
                                norm_x: clamp_norm_coord(pt.x),
                                norm_y: clamp_norm_coord(pt.y),
                            },
                            true,
                        );
                    } else if let Some(pt) = rel_pt {
                        self.send_cmd(
                            DesktopInputCommand::MotionRelative { dx: pt.x, dy: pt.y },
                            true,
                        );
                    }
                }
                MOUSE_WHEEL_KEYCODE => {
                    let (dx, dy) = ev.relative.as_ref().map_or((0.0, 0.0), |pt| {
                        (
                            if pt.x.is_finite() {
                                pt.x / PICO_WHEEL_UNITS_PER_DETENT
                            } else {
                                0.0
                            },
                            if pt.y.is_finite() {
                                pt.y / PICO_WHEEL_UNITS_PER_DETENT
                            } else {
                                0.0
                            },
                        )
                    });
                    if dx.abs() > f32::EPSILON || dy.abs() > f32::EPSILON {
                        self.send_cmd(DesktopInputCommand::PointerScroll { dx, dy }, false);
                    }
                }
                other => {
                    if let Some(evdev_button) = pico_mouse_button_to_evdev(other) {
                        self.send_cmd(
                            DesktopInputCommand::PointerButton {
                                evdev_button,
                                pressed: ev.down,
                            },
                            false,
                        );
                    } else {
                        tracing::trace!(
                            keycode = other,
                            down = ev.down,
                            "unmapped mouse InputDeviceEvent keycode"
                        );
                    }
                }
            },
            InputDeviceType::KeyboardApple
            | InputDeviceType::KeyboardWindows
            | InputDeviceType::KeyboardUInput
            | InputDeviceType::KeyboardAndroid => {
                if let Some(evdev_key) = input_device_key_to_evdev(dev_type, ev.keycode) {
                    self.send_cmd(
                        DesktopInputCommand::Key {
                            evdev_key,
                            pressed: ev.down,
                        },
                        false,
                    );
                } else {
                    tracing::trace!(
                        ?dev_type,
                        keycode = ev.keycode,
                        down = ev.down,
                        "unmapped keyboard InputDeviceEvent keycode"
                    );
                }
            }
        }
    }

    /// Inject logical mouse wheel detents (`+dx` = right, `+dy` = scroll UP) into the local desktop.
    pub fn inject_pointer_scroll(&mut self, dx: f32, dy: f32) {
        let valid_x = if dx.is_finite() { dx } else { 0.0 };
        let valid_y = if dy.is_finite() { dy } else { 0.0 };
        if valid_x.abs() > f32::EPSILON || valid_y.abs() > f32::EPSILON {
            self.send_cmd(
                DesktopInputCommand::PointerScroll {
                    dx: valid_x,
                    dy: valid_y,
                },
                false,
            );
        }
    }

    /// Release all currently pressed mouse buttons and keyboard keys (anti-stuck-key safeguard).
    pub fn release_all_pressed(&mut self) {
        self.send_cmd(DesktopInputCommand::ReleaseAll, false);
    }

    /// Gracefully release held keys and stop the background input worker thread.
    pub fn shutdown(&mut self) {
        if let Some(cancel_tx) = self.portal_cancel_tx.take() {
            let _ = cancel_tx.send(true);
        }
        if let Some(queue) = self.queue.take() {
            queue.request_shutdown();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DesktopInputInjector {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_portal_remote_stream_matches_9digit_display_id_by_index_without_connector_or_origin()
    {
        let displays = vec![
            DisplayTargetGeometry {
                display_id: "100000001".to_owned(),
                connector_name: String::new(),
                origin_x: 100,
                origin_y: 200,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "200000002".to_owned(),
                connector_name: String::new(),
                origin_x: 2020,
                origin_y: 200,
                width: 2560,
                height: 1440,
            },
        ];
        // Portal streams omit mapping_id and report unmatched (0, 0) origins.
        let streams = vec![
            PortalRemoteStreamTarget {
                stream_id: 11,
                mapping_id: None,
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            PortalRemoteStreamTarget {
                stream_id: 22,
                mapping_id: None,
                origin_x: 0,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ];

        let primary = select_portal_remote_stream(&streams, &displays, "100000001")
            .expect("must select primary stream by display index");
        assert_eq!(primary.stream_id, 11);

        let secondary = select_portal_remote_stream(&streams, &displays, "200000002")
            .expect("must select secondary stream by 9-digit display_id index fallback");
        assert_eq!(secondary.stream_id, 22);

        // Legacy `pico_phys_` prefix fallback remains intact.
        let legacy = select_portal_remote_stream(&streams, &displays, "pico_phys_1")
            .expect("legacy pico_phys_1 fallback must still resolve index 1");
        assert_eq!(legacy.stream_id, 22);
    }
}
