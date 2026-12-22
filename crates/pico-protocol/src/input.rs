//! Pure stateless input keycode mapping tables, pointer/button constants, and cursor style enum.
//!
//! Zero I/O, zero `libc` dependency, zero global mutable state. All Linux `evdev` constants align
//! with standard Linux UAPI `<linux/input-event-codes.h>`.

use crate::messages::InputDeviceType;

/// Standard Linux `evdev` key and mouse button codes (`<linux/input-event-codes.h>`).
pub mod evdev {
    pub const KEY_ESC: u16 = 1;
    pub const KEY_1: u16 = 2;
    pub const KEY_2: u16 = 3;
    pub const KEY_3: u16 = 4;
    pub const KEY_4: u16 = 5;
    pub const KEY_5: u16 = 6;
    pub const KEY_6: u16 = 7;
    pub const KEY_7: u16 = 8;
    pub const KEY_8: u16 = 9;
    pub const KEY_9: u16 = 10;
    pub const KEY_0: u16 = 11;
    pub const KEY_MINUS: u16 = 12;
    pub const KEY_EQUAL: u16 = 13;
    pub const KEY_BACKSPACE: u16 = 14;
    pub const KEY_TAB: u16 = 15;
    pub const KEY_Q: u16 = 16;
    pub const KEY_W: u16 = 17;
    pub const KEY_E: u16 = 18;
    pub const KEY_R: u16 = 19;
    pub const KEY_T: u16 = 20;
    pub const KEY_Y: u16 = 21;
    pub const KEY_U: u16 = 22;
    pub const KEY_I: u16 = 23;
    pub const KEY_O: u16 = 24;
    pub const KEY_P: u16 = 25;
    pub const KEY_LEFTBRACE: u16 = 26;
    pub const KEY_RIGHTBRACE: u16 = 27;
    pub const KEY_ENTER: u16 = 28;
    pub const KEY_LEFTCTRL: u16 = 29;
    pub const KEY_A: u16 = 30;
    pub const KEY_S: u16 = 31;
    pub const KEY_D: u16 = 32;
    pub const KEY_F: u16 = 33;
    pub const KEY_G: u16 = 34;
    pub const KEY_H: u16 = 35;
    pub const KEY_J: u16 = 36;
    pub const KEY_K: u16 = 37;
    pub const KEY_L: u16 = 38;
    pub const KEY_SEMICOLON: u16 = 39;
    pub const KEY_APOSTROPHE: u16 = 40;
    pub const KEY_GRAVE: u16 = 41;
    pub const KEY_LEFTSHIFT: u16 = 42;
    pub const KEY_BACKSLASH: u16 = 43;
    pub const KEY_Z: u16 = 44;
    pub const KEY_X: u16 = 45;
    pub const KEY_C: u16 = 46;
    pub const KEY_V: u16 = 47;
    pub const KEY_B: u16 = 48;
    pub const KEY_N: u16 = 49;
    pub const KEY_M: u16 = 50;
    pub const KEY_COMMA: u16 = 51;
    pub const KEY_DOT: u16 = 52;
    pub const KEY_SLASH: u16 = 53;
    pub const KEY_RIGHTSHIFT: u16 = 54;
    pub const KEY_KPASTERISK: u16 = 55;
    pub const KEY_LEFTALT: u16 = 56;
    pub const KEY_SPACE: u16 = 57;
    pub const KEY_CAPSLOCK: u16 = 58;
    pub const KEY_F1: u16 = 59;
    pub const KEY_F2: u16 = 60;
    pub const KEY_F3: u16 = 61;
    pub const KEY_F4: u16 = 62;
    pub const KEY_F5: u16 = 63;
    pub const KEY_F6: u16 = 64;
    pub const KEY_F7: u16 = 65;
    pub const KEY_F8: u16 = 66;
    pub const KEY_F9: u16 = 67;
    pub const KEY_F10: u16 = 68;
    pub const KEY_NUMLOCK: u16 = 69;
    pub const KEY_SCROLLLOCK: u16 = 70;
    pub const KEY_KP7: u16 = 71;
    pub const KEY_KP8: u16 = 72;
    pub const KEY_KP9: u16 = 73;
    pub const KEY_KPMINUS: u16 = 74;
    pub const KEY_KP4: u16 = 75;
    pub const KEY_KP5: u16 = 76;
    pub const KEY_KP6: u16 = 77;
    pub const KEY_KPPLUS: u16 = 78;
    pub const KEY_KP1: u16 = 79;
    pub const KEY_KP2: u16 = 80;
    pub const KEY_KP3: u16 = 81;
    pub const KEY_KP0: u16 = 82;
    pub const KEY_KPDOT: u16 = 83;
    pub const KEY_102ND: u16 = 86;
    pub const KEY_F11: u16 = 87;
    pub const KEY_F12: u16 = 88;
    pub const KEY_KPENTER: u16 = 96;
    pub const KEY_RIGHTCTRL: u16 = 97;
    pub const KEY_KPSLASH: u16 = 98;
    pub const KEY_SYSRQ: u16 = 99;
    pub const KEY_RIGHTALT: u16 = 100;
    pub const KEY_HOME: u16 = 102;
    pub const KEY_UP: u16 = 103;
    pub const KEY_PAGEUP: u16 = 104;
    pub const KEY_LEFT: u16 = 105;
    pub const KEY_RIGHT: u16 = 106;
    pub const KEY_END: u16 = 107;
    pub const KEY_DOWN: u16 = 108;
    pub const KEY_PAGEDOWN: u16 = 109;
    pub const KEY_INSERT: u16 = 110;
    pub const KEY_DELETE: u16 = 111;
    pub const KEY_MUTE: u16 = 113;
    pub const KEY_VOLUMEDOWN: u16 = 114;
    pub const KEY_VOLUMEUP: u16 = 115;
    pub const KEY_KPEQUAL: u16 = 117;
    pub const KEY_PAUSE: u16 = 119;
    pub const KEY_LEFTMETA: u16 = 125;
    pub const KEY_RIGHTMETA: u16 = 126;
    pub const KEY_COMPOSE: u16 = 127;
    pub const KEY_BACK: u16 = 158;
    pub const KEY_FORWARD: u16 = 159;
    pub const KEY_NEXTSONG: u16 = 163;
    pub const KEY_PLAYPAUSE: u16 = 164;
    pub const KEY_PREVIOUSSONG: u16 = 165;
    pub const KEY_STOPCD: u16 = 166;
    pub const KEY_F13: u16 = 183;
    pub const KEY_F14: u16 = 184;
    pub const KEY_F15: u16 = 185;
    pub const KEY_F16: u16 = 186;
    pub const KEY_F17: u16 = 187;
    pub const KEY_F18: u16 = 188;
    pub const KEY_F19: u16 = 189;
    pub const KEY_F20: u16 = 190;
    pub const KEY_F21: u16 = 191;
    pub const KEY_F22: u16 = 192;
    pub const KEY_F23: u16 = 193;
    pub const KEY_F24: u16 = 194;

    pub const BTN_LEFT: u32 = 0x110;
    pub const BTN_RIGHT: u32 = 0x111;
    pub const BTN_MIDDLE: u32 = 0x112;
    pub const BTN_SIDE: u32 = 0x113;
    pub const BTN_EXTRA: u32 = 0x114;
    pub const BTN_FORWARD: u32 = 0x115;
    pub const BTN_BACK: u32 = 0x116;
    pub const BTN_TASK: u32 = 0x117;

    /// Upper bound of standard Linux `KEY_*` codes (`KEY_MAX = 0x2ff`).
    pub const KEY_MAX: u16 = 0x2ff;
}

/// PICO Connect `MouseCursorStyleEvent.cursor_style` wire enumeration (`0..=11`).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[repr(i32)]
pub enum MouseCursorStyle {
    /// Unknown or hidden cursor (encoded as 0-byte proto3 payload).
    #[default]
    Unknown = 0,
    /// Standard default arrow pointer (`left_ptr` / `default`).
    Default = 1,
    /// Text I-beam cursor (`text` / `xterm`).
    Text = 2,
    /// Precision crosshair (`crosshair`).
    Crosshair = 3,
    /// Pointing hand (`pointer` / `hand2`).
    Hand = 4,
    /// Horizontal resize (`ew-resize` / `col-resize`).
    ResizeHorizontal = 5,
    /// Vertical resize (`ns-resize` / `row-resize`).
    ResizeVertical = 6,
    /// Top-left to bottom-right diagonal resize (`nwse-resize`).
    ResizeDiagonalNwse = 7,
    /// Top-right to bottom-left diagonal resize (`nesw-resize`).
    ResizeDiagonalNesw = 8,
    /// Open grab hand (`grab`).
    Grab = 9,
    /// Closed grabbing hand (`grabbing`).
    Grabbing = 10,
    /// Forbidden / not allowed (`not-allowed` / `crossed_circle`).
    NotAllowed = 11,
}

impl MouseCursorStyle {
    pub const ALL: [Self; 12] = [
        Self::Unknown,
        Self::Default,
        Self::Text,
        Self::Crosshair,
        Self::Hand,
        Self::ResizeHorizontal,
        Self::ResizeVertical,
        Self::ResizeDiagonalNwse,
        Self::ResizeDiagonalNesw,
        Self::Grab,
        Self::Grabbing,
        Self::NotAllowed,
    ];

    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unknown),
            1 => Some(Self::Default),
            2 => Some(Self::Text),
            3 => Some(Self::Crosshair),
            4 => Some(Self::Hand),
            5 => Some(Self::ResizeHorizontal),
            6 => Some(Self::ResizeVertical),
            7 => Some(Self::ResizeDiagonalNwse),
            8 => Some(Self::ResizeDiagonalNesw),
            9 => Some(Self::Grab),
            10 => Some(Self::Grabbing),
            11 => Some(Self::NotAllowed),
            _ => None,
        }
    }
}

/// `HMD -> PC` PICO `InputDeviceEvent` 鼠标按键位掩码（`device_type = Mouse (1)`，对齐 Android `MotionEvent.BUTTON_*`）。
pub const MOUSE_BTN_LEFT: i32 = 1;
pub const MOUSE_BTN_RIGHT: i32 = 2;
pub const MOUSE_BTN_MIDDLE: i32 = 4;
pub const MOUSE_BTN_SIDE: i32 = 8;
pub const MOUSE_BTN_EXTRA: i32 = 16;

/// `PC -> HMD` (PCH) PICO `InputDeviceEvent` 鼠标按键线缆编号（`device_type = Mouse (1)`，0-based）。
/// 对齐头显 `ReverseControlProcessor` 与官方 Windows 发送端：`0=Left(0x110), 1=Right(0x111), 2=Middle(0x112), 3=Back(0x116/278), 4=Forward(0x115/277)`。
pub const PCH_MOUSE_BTN_LEFT: i32 = 0;
pub const PCH_MOUSE_BTN_RIGHT: i32 = 1;
pub const PCH_MOUSE_BTN_MIDDLE: i32 = 2;
pub const PCH_MOUSE_BTN_BACK: i32 = 3;
pub const PCH_MOUSE_BTN_FORWARD: i32 = 4;

/// Android `MotionEvent` axis codes used in `MotionEvent.axis_type`.
pub const MOTION_AXIS_VSCROLL: i32 = 9;
pub const MOTION_AXIS_HSCROLL: i32 = 10;

/// 将入站 `HMD -> PC` PICO `InputDeviceEvent` 鼠标按键位掩码（`1/2/4/8/16`，或透传 Linux `BTN_*`）映射为 Linux evdev 按键码。
///
/// 注：`keycode = 0`（`HMD_MOUSE_SCROLL_KEYCODE`）、`MOUSE_MOVE_KEYCODE (100)` 与 `MOUSE_WHEEL_KEYCODE (101)` 非按键码，返回 `None`。
pub const fn pico_mouse_button_to_evdev(keycode: i32) -> Option<u32> {
    match keycode {
        MOUSE_BTN_LEFT => Some(evdev::BTN_LEFT),
        MOUSE_BTN_RIGHT => Some(evdev::BTN_RIGHT),
        MOUSE_BTN_MIDDLE => Some(evdev::BTN_MIDDLE),
        MOUSE_BTN_SIDE => Some(evdev::BTN_SIDE),
        MOUSE_BTN_EXTRA => Some(evdev::BTN_EXTRA),
        0x110..=0x117 => Some(keycode as u32),
        _ => None,
    }
}

/// 将 Linux evdev 鼠标按键（`BTN_LEFT..=BTN_BACK`）映射为出站 `PC -> HMD` (PCH) 线缆编号（`0..=4`）。
pub const fn evdev_mouse_button_to_pico(evdev_btn: u32) -> Option<i32> {
    match evdev_btn {
        evdev::BTN_LEFT => Some(PCH_MOUSE_BTN_LEFT),
        evdev::BTN_RIGHT => Some(PCH_MOUSE_BTN_RIGHT),
        evdev::BTN_MIDDLE => Some(PCH_MOUSE_BTN_MIDDLE),
        evdev::BTN_SIDE | evdev::BTN_BACK => Some(PCH_MOUSE_BTN_BACK),
        evdev::BTN_EXTRA | evdev::BTN_FORWARD => Some(PCH_MOUSE_BTN_FORWARD),
        _ => None,
    }
}

/// PICO wire wheel units per single mouse wheel detent (aligned with official `20.0` per detent).
pub const PICO_WHEEL_UNITS_PER_DETENT: f32 = 20.0;
/// Wayland v8 `axis_value120` / libei `scroll_discrete` units corresponding to one wheel detent.
pub const SCROLL_VALUE120_PER_DETENT: f32 = 120.0;

/// Map an incoming `InputDeviceEvent` keyboard keycode to a standard Linux `evdev` keycode (`u16`).
pub const fn input_device_key_to_evdev(device_type: InputDeviceType, keycode: i32) -> Option<u16> {
    match device_type {
        InputDeviceType::KeyboardUInput => {
            if keycode >= 1 && keycode <= evdev::KEY_MAX as i32 {
                Some(keycode as u16)
            } else {
                None
            }
        }
        InputDeviceType::KeyboardWindows => windows_vk_to_evdev(keycode),
        InputDeviceType::KeyboardApple => apple_carbon_to_evdev(keycode),
        InputDeviceType::KeyboardAndroid => android_keycode_to_evdev(keycode),
        InputDeviceType::KeyboardReset | InputDeviceType::Mouse => None,
    }
}

/// Map a Microsoft Windows Virtual-Key code (`VK_*`) to a standard Linux `evdev` keycode.
pub const fn windows_vk_to_evdev(vk: i32) -> Option<u16> {
    use evdev::*;
    match vk {
        0x08 => Some(KEY_BACKSPACE),    // VK_BACK
        0x09 => Some(KEY_TAB),          // VK_TAB
        0x0D => Some(KEY_ENTER),        // VK_RETURN
        0x10 => Some(KEY_LEFTSHIFT),    // VK_SHIFT
        0x11 => Some(KEY_LEFTCTRL),     // VK_CONTROL
        0x12 => Some(KEY_LEFTALT),      // VK_MENU
        0x13 => Some(KEY_PAUSE),        // VK_PAUSE
        0x14 => Some(KEY_CAPSLOCK),     // VK_CAPITAL
        0x1B => Some(KEY_ESC),          // VK_ESCAPE
        0x20 => Some(KEY_SPACE),        // VK_SPACE
        0x21 => Some(KEY_PAGEUP),       // VK_PRIOR
        0x22 => Some(KEY_PAGEDOWN),     // VK_NEXT
        0x23 => Some(KEY_END),          // VK_END
        0x24 => Some(KEY_HOME),         // VK_HOME
        0x25 => Some(KEY_LEFT),         // VK_LEFT
        0x26 => Some(KEY_UP),           // VK_UP
        0x27 => Some(KEY_RIGHT),        // VK_RIGHT
        0x28 => Some(KEY_DOWN),         // VK_DOWN
        0x2C => Some(KEY_SYSRQ),        // VK_SNAPSHOT
        0x2D => Some(KEY_INSERT),       // VK_INSERT
        0x2E => Some(KEY_DELETE),       // VK_DELETE
        0x30 => Some(KEY_0),            // '0'
        0x31 => Some(KEY_1),            // '1'
        0x32 => Some(KEY_2),            // '2'
        0x33 => Some(KEY_3),            // '3'
        0x34 => Some(KEY_4),            // '4'
        0x35 => Some(KEY_5),            // '5'
        0x36 => Some(KEY_6),            // '6'
        0x37 => Some(KEY_7),            // '7'
        0x38 => Some(KEY_8),            // '8'
        0x39 => Some(KEY_9),            // '9'
        0x41 => Some(KEY_A),            // 'A'
        0x42 => Some(KEY_B),            // 'B'
        0x43 => Some(KEY_C),            // 'C'
        0x44 => Some(KEY_D),            // 'D'
        0x45 => Some(KEY_E),            // 'E'
        0x46 => Some(KEY_F),            // 'F'
        0x47 => Some(KEY_G),            // 'G'
        0x48 => Some(KEY_H),            // 'H'
        0x49 => Some(KEY_I),            // 'I'
        0x4A => Some(KEY_J),            // 'J'
        0x4B => Some(KEY_K),            // 'K'
        0x4C => Some(KEY_L),            // 'L'
        0x4D => Some(KEY_M),            // 'M'
        0x4E => Some(KEY_N),            // 'N'
        0x4F => Some(KEY_O),            // 'O'
        0x50 => Some(KEY_P),            // 'P'
        0x51 => Some(KEY_Q),            // 'Q'
        0x52 => Some(KEY_R),            // 'R'
        0x53 => Some(KEY_S),            // 'S'
        0x54 => Some(KEY_T),            // 'T'
        0x55 => Some(KEY_U),            // 'U'
        0x56 => Some(KEY_V),            // 'V'
        0x57 => Some(KEY_W),            // 'W'
        0x58 => Some(KEY_X),            // 'X'
        0x59 => Some(KEY_Y),            // 'Y'
        0x5A => Some(KEY_Z),            // 'Z'
        0x5B => Some(KEY_LEFTMETA),     // VK_LWIN
        0x5C => Some(KEY_RIGHTMETA),    // VK_RWIN
        0x5D => Some(KEY_COMPOSE),      // VK_APPS
        0x60 => Some(KEY_KP0),          // VK_NUMPAD0
        0x61 => Some(KEY_KP1),          // VK_NUMPAD1
        0x62 => Some(KEY_KP2),          // VK_NUMPAD2
        0x63 => Some(KEY_KP3),          // VK_NUMPAD3
        0x64 => Some(KEY_KP4),          // VK_NUMPAD4
        0x65 => Some(KEY_KP5),          // VK_NUMPAD5
        0x66 => Some(KEY_KP6),          // VK_NUMPAD6
        0x67 => Some(KEY_KP7),          // VK_NUMPAD7
        0x68 => Some(KEY_KP8),          // VK_NUMPAD8
        0x69 => Some(KEY_KP9),          // VK_NUMPAD9
        0x6A => Some(KEY_KPASTERISK),   // VK_MULTIPLY
        0x6B => Some(KEY_KPPLUS),       // VK_ADD
        0x6D => Some(KEY_KPMINUS),      // VK_SUBTRACT
        0x6E => Some(KEY_KPDOT),        // VK_DECIMAL
        0x6F => Some(KEY_KPSLASH),      // VK_DIVIDE
        0x70 => Some(KEY_F1),           // VK_F1
        0x71 => Some(KEY_F2),           // VK_F2
        0x72 => Some(KEY_F3),           // VK_F3
        0x73 => Some(KEY_F4),           // VK_F4
        0x74 => Some(KEY_F5),           // VK_F5
        0x75 => Some(KEY_F6),           // VK_F6
        0x76 => Some(KEY_F7),           // VK_F7
        0x77 => Some(KEY_F8),           // VK_F8
        0x78 => Some(KEY_F9),           // VK_F9
        0x79 => Some(KEY_F10),          // VK_F10
        0x7A => Some(KEY_F11),          // VK_F11
        0x7B => Some(KEY_F12),          // VK_F12
        0x7C => Some(KEY_F13),          // VK_F13
        0x7D => Some(KEY_F14),          // VK_F14
        0x7E => Some(KEY_F15),          // VK_F15
        0x7F => Some(KEY_F16),          // VK_F16
        0x80 => Some(KEY_F17),          // VK_F17
        0x81 => Some(KEY_F18),          // VK_F18
        0x82 => Some(KEY_F19),          // VK_F19
        0x83 => Some(KEY_F20),          // VK_F20
        0x84 => Some(KEY_F21),          // VK_F21
        0x85 => Some(KEY_F22),          // VK_F22
        0x86 => Some(KEY_F23),          // VK_F23
        0x87 => Some(KEY_F24),          // VK_F24
        0x90 => Some(KEY_NUMLOCK),      // VK_NUMLOCK
        0x91 => Some(KEY_SCROLLLOCK),   // VK_SCROLL
        0xA0 => Some(KEY_LEFTSHIFT),    // VK_LSHIFT
        0xA1 => Some(KEY_RIGHTSHIFT),   // VK_RSHIFT
        0xA2 => Some(KEY_LEFTCTRL),     // VK_LCONTROL
        0xA3 => Some(KEY_RIGHTCTRL),    // VK_RCONTROL
        0xA4 => Some(KEY_LEFTALT),      // VK_LMENU
        0xA5 => Some(KEY_RIGHTALT),     // VK_RMENU
        0xA6 => Some(KEY_BACK),         // VK_BROWSER_BACK
        0xA7 => Some(KEY_FORWARD),      // VK_BROWSER_FORWARD
        0xAD => Some(KEY_MUTE),         // VK_VOLUME_MUTE
        0xAE => Some(KEY_VOLUMEDOWN),   // VK_VOLUME_DOWN
        0xAF => Some(KEY_VOLUMEUP),     // VK_VOLUME_UP
        0xB0 => Some(KEY_NEXTSONG),     // VK_MEDIA_NEXT_TRACK
        0xB1 => Some(KEY_PREVIOUSSONG), // VK_MEDIA_PREV_TRACK
        0xB2 => Some(KEY_STOPCD),       // VK_MEDIA_STOP
        0xB3 => Some(KEY_PLAYPAUSE),    // VK_MEDIA_PLAY_PAUSE
        0xBA => Some(KEY_SEMICOLON),    // VK_OEM_1 (;)
        0xBB => Some(KEY_EQUAL),        // VK_OEM_PLUS (=)
        0xBC => Some(KEY_COMMA),        // VK_OEM_COMMA (,)
        0xBD => Some(KEY_MINUS),        // VK_OEM_MINUS (-)
        0xBE => Some(KEY_DOT),          // VK_OEM_PERIOD (.)
        0xBF => Some(KEY_SLASH),        // VK_OEM_2 (/)
        0xC0 => Some(KEY_GRAVE),        // VK_OEM_3 (`)
        0xDB => Some(KEY_LEFTBRACE),    // VK_OEM_4 ([)
        0xDC => Some(KEY_BACKSLASH),    // VK_OEM_5 (\)
        0xDD => Some(KEY_RIGHTBRACE),   // VK_OEM_6 (])
        0xDE => Some(KEY_APOSTROPHE),   // VK_OEM_7 (')
        0xE2 => Some(KEY_102ND),        // VK_OEM_102
        _ => None,
    }
}

/// Map an Apple Carbon virtual keycode (`kVK_*` from `<HIToolbox/Events.h>`) to Linux `evdev`.
pub const fn apple_carbon_to_evdev(keycode: i32) -> Option<u16> {
    use evdev::*;
    match keycode {
        0x00 => Some(KEY_A),
        0x01 => Some(KEY_S),
        0x02 => Some(KEY_D),
        0x03 => Some(KEY_F),
        0x04 => Some(KEY_H),
        0x05 => Some(KEY_G),
        0x06 => Some(KEY_Z),
        0x07 => Some(KEY_X),
        0x08 => Some(KEY_C),
        0x09 => Some(KEY_V),
        0x0A => Some(KEY_102ND),
        0x0B => Some(KEY_B),
        0x0C => Some(KEY_Q),
        0x0D => Some(KEY_W),
        0x0E => Some(KEY_E),
        0x0F => Some(KEY_R),
        0x10 => Some(KEY_Y),
        0x11 => Some(KEY_T),
        0x12 => Some(KEY_1),
        0x13 => Some(KEY_2),
        0x14 => Some(KEY_3),
        0x15 => Some(KEY_4),
        0x16 => Some(KEY_6),
        0x17 => Some(KEY_5),
        0x18 => Some(KEY_EQUAL),
        0x19 => Some(KEY_9),
        0x1A => Some(KEY_7),
        0x1B => Some(KEY_MINUS),
        0x1C => Some(KEY_8),
        0x1D => Some(KEY_0),
        0x1E => Some(KEY_RIGHTBRACE),
        0x1F => Some(KEY_O),
        0x20 => Some(KEY_U),
        0x21 => Some(KEY_LEFTBRACE),
        0x22 => Some(KEY_I),
        0x23 => Some(KEY_P),
        0x24 => Some(KEY_ENTER),
        0x25 => Some(KEY_L),
        0x26 => Some(KEY_J),
        0x27 => Some(KEY_APOSTROPHE),
        0x28 => Some(KEY_K),
        0x29 => Some(KEY_SEMICOLON),
        0x2A => Some(KEY_BACKSLASH),
        0x2B => Some(KEY_COMMA),
        0x2C => Some(KEY_SLASH),
        0x2D => Some(KEY_N),
        0x2E => Some(KEY_M),
        0x2F => Some(KEY_DOT),
        0x30 => Some(KEY_TAB),
        0x31 => Some(KEY_SPACE),
        0x32 => Some(KEY_GRAVE),
        0x33 => Some(KEY_BACKSPACE),
        0x35 => Some(KEY_ESC),
        0x36 => Some(KEY_RIGHTMETA),
        0x37 => Some(KEY_LEFTMETA),
        0x38 => Some(KEY_LEFTSHIFT),
        0x39 => Some(KEY_CAPSLOCK),
        0x3A => Some(KEY_LEFTALT),
        0x3B => Some(KEY_LEFTCTRL),
        0x3C => Some(KEY_RIGHTSHIFT),
        0x3D => Some(KEY_RIGHTALT),
        0x3E => Some(KEY_RIGHTCTRL),
        0x40 => Some(KEY_F17),
        0x41 => Some(KEY_KPDOT),
        0x43 => Some(KEY_KPASTERISK),
        0x45 => Some(KEY_KPPLUS),
        0x47 => Some(KEY_NUMLOCK),
        0x48 => Some(KEY_VOLUMEUP),
        0x49 => Some(KEY_VOLUMEDOWN),
        0x4A => Some(KEY_MUTE),
        0x4B => Some(KEY_KPSLASH),
        0x4C => Some(KEY_KPENTER),
        0x4E => Some(KEY_KPMINUS),
        0x4F => Some(KEY_F18),
        0x50 => Some(KEY_F19),
        0x51 => Some(KEY_KPEQUAL),
        0x52 => Some(KEY_KP0),
        0x53 => Some(KEY_KP1),
        0x54 => Some(KEY_KP2),
        0x55 => Some(KEY_KP3),
        0x56 => Some(KEY_KP4),
        0x57 => Some(KEY_KP5),
        0x58 => Some(KEY_KP6),
        0x59 => Some(KEY_KP7),
        0x5A => Some(KEY_F20),
        0x5B => Some(KEY_KP8),
        0x5C => Some(KEY_KP9),
        0x60 => Some(KEY_F5),
        0x61 => Some(KEY_F6),
        0x62 => Some(KEY_F7),
        0x63 => Some(KEY_F3),
        0x64 => Some(KEY_F8),
        0x65 => Some(KEY_F9),
        0x67 => Some(KEY_F11),
        0x69 => Some(KEY_F13),
        0x6A => Some(KEY_F16),
        0x6B => Some(KEY_F14),
        0x6D => Some(KEY_F10),
        0x6F => Some(KEY_F12),
        0x71 => Some(KEY_F15),
        0x72 => Some(KEY_INSERT),
        0x73 => Some(KEY_HOME),
        0x74 => Some(KEY_PAGEUP),
        0x75 => Some(KEY_DELETE),
        0x76 => Some(KEY_F4),
        0x77 => Some(KEY_END),
        0x78 => Some(KEY_F2),
        0x79 => Some(KEY_PAGEDOWN),
        0x7A => Some(KEY_F1),
        0x7B => Some(KEY_LEFT),
        0x7C => Some(KEY_RIGHT),
        0x7D => Some(KEY_DOWN),
        0x7E => Some(KEY_UP),
        _ => None,
    }
}

/// Map an Android `AKEYCODE_*` (`<android/keycodes.h>`) to a standard Linux `evdev` keycode.
pub const fn android_keycode_to_evdev(keycode: i32) -> Option<u16> {
    use evdev::*;
    match keycode {
        4 => Some(KEY_BACK),          // AKEYCODE_BACK
        7 => Some(KEY_0),             // AKEYCODE_0
        8 => Some(KEY_1),             // AKEYCODE_1
        9 => Some(KEY_2),             // AKEYCODE_2
        10 => Some(KEY_3),            // AKEYCODE_3
        11 => Some(KEY_4),            // AKEYCODE_4
        12 => Some(KEY_5),            // AKEYCODE_5
        13 => Some(KEY_6),            // AKEYCODE_6
        14 => Some(KEY_7),            // AKEYCODE_7
        15 => Some(KEY_8),            // AKEYCODE_8
        16 => Some(KEY_9),            // AKEYCODE_9
        19 => Some(KEY_UP),           // AKEYCODE_DPAD_UP
        20 => Some(KEY_DOWN),         // AKEYCODE_DPAD_DOWN
        21 => Some(KEY_LEFT),         // AKEYCODE_DPAD_LEFT
        22 => Some(KEY_RIGHT),        // AKEYCODE_DPAD_RIGHT
        24 => Some(KEY_VOLUMEUP),     // AKEYCODE_VOLUME_UP
        25 => Some(KEY_VOLUMEDOWN),   // AKEYCODE_VOLUME_DOWN
        29 => Some(KEY_A),            // AKEYCODE_A
        30 => Some(KEY_B),            // AKEYCODE_B
        31 => Some(KEY_C),            // AKEYCODE_C
        32 => Some(KEY_D),            // AKEYCODE_D
        33 => Some(KEY_E),            // AKEYCODE_E
        34 => Some(KEY_F),            // AKEYCODE_F
        35 => Some(KEY_G),            // AKEYCODE_G
        36 => Some(KEY_H),            // AKEYCODE_H
        37 => Some(KEY_I),            // AKEYCODE_I
        38 => Some(KEY_J),            // AKEYCODE_J
        39 => Some(KEY_K),            // AKEYCODE_K
        40 => Some(KEY_L),            // AKEYCODE_L
        41 => Some(KEY_M),            // AKEYCODE_M
        42 => Some(KEY_N),            // AKEYCODE_N
        43 => Some(KEY_O),            // AKEYCODE_O
        44 => Some(KEY_P),            // AKEYCODE_P
        45 => Some(KEY_Q),            // AKEYCODE_Q
        46 => Some(KEY_R),            // AKEYCODE_R
        47 => Some(KEY_S),            // AKEYCODE_S
        48 => Some(KEY_T),            // AKEYCODE_T
        49 => Some(KEY_U),            // AKEYCODE_U
        50 => Some(KEY_V),            // AKEYCODE_V
        51 => Some(KEY_W),            // AKEYCODE_W
        52 => Some(KEY_X),            // AKEYCODE_X
        53 => Some(KEY_Y),            // AKEYCODE_Y
        54 => Some(KEY_Z),            // AKEYCODE_Z
        55 => Some(KEY_COMMA),        // AKEYCODE_COMMA
        56 => Some(KEY_DOT),          // AKEYCODE_PERIOD
        57 => Some(KEY_LEFTALT),      // AKEYCODE_ALT_LEFT
        58 => Some(KEY_RIGHTALT),     // AKEYCODE_ALT_RIGHT
        59 => Some(KEY_LEFTSHIFT),    // AKEYCODE_SHIFT_LEFT
        60 => Some(KEY_RIGHTSHIFT),   // AKEYCODE_SHIFT_RIGHT
        61 => Some(KEY_TAB),          // AKEYCODE_TAB
        62 => Some(KEY_SPACE),        // AKEYCODE_SPACE
        66 => Some(KEY_ENTER),        // AKEYCODE_ENTER
        67 => Some(KEY_BACKSPACE),    // AKEYCODE_DEL
        68 => Some(KEY_GRAVE),        // AKEYCODE_GRAVE
        69 => Some(KEY_MINUS),        // AKEYCODE_MINUS
        70 => Some(KEY_EQUAL),        // AKEYCODE_EQUALS
        71 => Some(KEY_LEFTBRACE),    // AKEYCODE_LEFT_BRACKET
        72 => Some(KEY_RIGHTBRACE),   // AKEYCODE_RIGHT_BRACKET
        73 => Some(KEY_BACKSLASH),    // AKEYCODE_BACKSLASH
        74 => Some(KEY_SEMICOLON),    // AKEYCODE_SEMICOLON
        75 => Some(KEY_APOSTROPHE),   // AKEYCODE_APOSTROPHE
        76 => Some(KEY_SLASH),        // AKEYCODE_SLASH
        82 => Some(KEY_COMPOSE),      // AKEYCODE_MENU
        85 => Some(KEY_PLAYPAUSE),    // AKEYCODE_MEDIA_PLAY_PAUSE
        86 => Some(KEY_STOPCD),       // AKEYCODE_MEDIA_STOP
        87 => Some(KEY_NEXTSONG),     // AKEYCODE_MEDIA_NEXT
        88 => Some(KEY_PREVIOUSSONG), // AKEYCODE_MEDIA_PREVIOUS
        92 => Some(KEY_PAGEUP),       // AKEYCODE_PAGE_UP
        93 => Some(KEY_PAGEDOWN),     // AKEYCODE_PAGE_DOWN
        111 => Some(KEY_ESC),         // AKEYCODE_ESCAPE
        112 => Some(KEY_DELETE),      // AKEYCODE_FORWARD_DEL
        113 => Some(KEY_LEFTCTRL),    // AKEYCODE_CTRL_LEFT
        114 => Some(KEY_RIGHTCTRL),   // AKEYCODE_CTRL_RIGHT
        115 => Some(KEY_CAPSLOCK),    // AKEYCODE_CAPS_LOCK
        116 => Some(KEY_SCROLLLOCK),  // AKEYCODE_SCROLL_LOCK
        117 => Some(KEY_LEFTMETA),    // AKEYCODE_META_LEFT
        118 => Some(KEY_RIGHTMETA),   // AKEYCODE_META_RIGHT
        120 => Some(KEY_SYSRQ),       // AKEYCODE_SYSRQ
        121 => Some(KEY_PAUSE),       // AKEYCODE_BREAK
        122 => Some(KEY_HOME),        // AKEYCODE_MOVE_HOME
        123 => Some(KEY_END),         // AKEYCODE_MOVE_END
        124 => Some(KEY_INSERT),      // AKEYCODE_INSERT
        125 => Some(KEY_FORWARD),     // AKEYCODE_FORWARD
        131 => Some(KEY_F1),          // AKEYCODE_F1
        132 => Some(KEY_F2),          // AKEYCODE_F2
        133 => Some(KEY_F3),          // AKEYCODE_F3
        134 => Some(KEY_F4),          // AKEYCODE_F4
        135 => Some(KEY_F5),          // AKEYCODE_F5
        136 => Some(KEY_F6),          // AKEYCODE_F6
        137 => Some(KEY_F7),          // AKEYCODE_F7
        138 => Some(KEY_F8),          // AKEYCODE_F8
        139 => Some(KEY_F9),          // AKEYCODE_F9
        140 => Some(KEY_F10),         // AKEYCODE_F10
        141 => Some(KEY_F11),         // AKEYCODE_F11
        142 => Some(KEY_F12),         // AKEYCODE_F12
        143 => Some(KEY_NUMLOCK),     // AKEYCODE_NUM_LOCK
        144 => Some(KEY_KP0),         // AKEYCODE_NUMPAD_0
        145 => Some(KEY_KP1),         // AKEYCODE_NUMPAD_1
        146 => Some(KEY_KP2),         // AKEYCODE_NUMPAD_2
        147 => Some(KEY_KP3),         // AKEYCODE_NUMPAD_3
        148 => Some(KEY_KP4),         // AKEYCODE_NUMPAD_4
        149 => Some(KEY_KP5),         // AKEYCODE_NUMPAD_5
        150 => Some(KEY_KP6),         // AKEYCODE_NUMPAD_6
        151 => Some(KEY_KP7),         // AKEYCODE_NUMPAD_7
        152 => Some(KEY_KP8),         // AKEYCODE_NUMPAD_8
        153 => Some(KEY_KP9),         // AKEYCODE_NUMPAD_9
        154 => Some(KEY_KPSLASH),     // AKEYCODE_NUMPAD_DIVIDE
        155 => Some(KEY_KPASTERISK),  // AKEYCODE_NUMPAD_MULTIPLY
        156 => Some(KEY_KPMINUS),     // AKEYCODE_NUMPAD_SUBTRACT
        157 => Some(KEY_KPPLUS),      // AKEYCODE_NUMPAD_ADD
        158 => Some(KEY_KPDOT),       // AKEYCODE_NUMPAD_DOT
        160 => Some(KEY_KPENTER),     // AKEYCODE_NUMPAD_ENTER
        161 => Some(KEY_KPEQUAL),     // AKEYCODE_NUMPAD_EQUALS
        164 => Some(KEY_MUTE),        // AKEYCODE_VOLUME_MUTE
        _ => None,
    }
}
