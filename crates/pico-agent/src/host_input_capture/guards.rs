use std::collections::BTreeSet;

use pico_protocol::input::evdev::{KEY_K, KEY_LEFTALT, KEY_LEFTCTRL, KEY_RIGHTALT, KEY_RIGHTCTRL};
use pico_protocol::messages::InputDeviceEvent;

// =============================================================================
// 1. Pure `Ctrl + Alt + K` Shortcut Escape Tracker & Held Key/Button Guards
// =============================================================================

/// Action returned by [`ShortcutEscapeTracker::on_key`] for each incoming evdev key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutKeyDecision {
    /// Forward this key event normally when keyboard forwarding is active.
    Forward,
    /// Swallow this key event (do not forward to headset).
    Swallow,
    /// `Ctrl+Alt+K` pressed while PCH engaged: immediately exit capture once and swallow `K`.
    TriggerExit,
}

/// Deterministic tracker for `LeftCtrl`/`RightCtrl` + `LeftAlt`/`RightAlt` + `KEY_K` escape
/// disconnect. Guarantees a single clean exit on press and never triggers on key repeat or
/// modifier release ordering, and never activates capture from State A.
#[derive(Clone, Debug, Default)]
pub struct ShortcutEscapeTracker {
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    swallowed_k_release: bool,
    exit_latched: bool,
}

impl ShortcutEscapeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn is_ctrl_held(&self) -> bool {
        self.left_ctrl || self.right_ctrl
    }

    pub const fn is_alt_held(&self) -> bool {
        self.left_alt || self.right_alt
    }

    pub fn on_key(
        &mut self,
        evdev_key: u16,
        pressed: bool,
        currently_engaged: bool,
    ) -> ShortcutKeyDecision {
        self.on_key_with_kernel_modifiers(evdev_key, pressed, false, false, currently_engaged)
    }

    /// Process an evdev key press/release while optionally incorporating kernel `EVIOCGKEY`
    /// modifier state (covers modifiers held prior to opening the device).
    pub fn on_key_with_kernel_modifiers(
        &mut self,
        evdev_key: u16,
        pressed: bool,
        kernel_ctrl_held: bool,
        kernel_alt_held: bool,
        currently_engaged: bool,
    ) -> ShortcutKeyDecision {
        match evdev_key {
            KEY_LEFTCTRL => {
                self.left_ctrl = pressed;
                if !pressed
                    && !self.is_ctrl_held()
                    && !self.is_alt_held()
                    && !self.swallowed_k_release
                {
                    self.exit_latched = false;
                }
                return ShortcutKeyDecision::Forward;
            }
            KEY_RIGHTCTRL => {
                self.right_ctrl = pressed;
                if !pressed
                    && !self.is_ctrl_held()
                    && !self.is_alt_held()
                    && !self.swallowed_k_release
                {
                    self.exit_latched = false;
                }
                return ShortcutKeyDecision::Forward;
            }
            KEY_LEFTALT => {
                self.left_alt = pressed;
                if !pressed
                    && !self.is_ctrl_held()
                    && !self.is_alt_held()
                    && !self.swallowed_k_release
                {
                    self.exit_latched = false;
                }
                return ShortcutKeyDecision::Forward;
            }
            KEY_RIGHTALT => {
                self.right_alt = pressed;
                if !pressed
                    && !self.is_ctrl_held()
                    && !self.is_alt_held()
                    && !self.swallowed_k_release
                {
                    self.exit_latched = false;
                }
                return ShortcutKeyDecision::Forward;
            }
            KEY_K => {
                let ctrl_held = self.is_ctrl_held() || kernel_ctrl_held;
                let alt_held = self.is_alt_held() || kernel_alt_held;
                if pressed {
                    if self.exit_latched || self.swallowed_k_release {
                        self.swallowed_k_release = true;
                        return ShortcutKeyDecision::Swallow;
                    }
                    if ctrl_held && alt_held {
                        self.swallowed_k_release = true;
                        if currently_engaged {
                            self.exit_latched = true;
                            return ShortcutKeyDecision::TriggerExit;
                        }
                        return ShortcutKeyDecision::Swallow;
                    }
                } else if self.swallowed_k_release {
                    self.swallowed_k_release = false;
                    if !self.is_ctrl_held() && !self.is_alt_held() {
                        self.exit_latched = false;
                    }
                    return ShortcutKeyDecision::Swallow;
                }
                return ShortcutKeyDecision::Forward;
            }
            _ => {}
        }
        ShortcutKeyDecision::Forward
    }

    pub fn reset_modifiers(&mut self) {
        self.left_ctrl = false;
        self.right_ctrl = false;
        self.left_alt = false;
        self.right_alt = false;
    }

    pub fn clear_exit_latch(&mut self) {
        self.exit_latched = false;
        self.swallowed_k_release = false;
    }
}

/// Tracks mouse buttons forwarded to the headset so every held button is cleanly released on exit.
#[derive(Clone, Debug, Default)]
pub(super) struct ForwardedButtonsGuard {
    pressed_evdev_buttons: BTreeSet<u32>,
}

impl ForwardedButtonsGuard {
    pub(super) fn is_pressed(&self, evdev_button: u32) -> bool {
        self.pressed_evdev_buttons.contains(&evdev_button)
    }

    pub(super) fn record(&mut self, evdev_button: u32, pressed: bool) {
        if pressed {
            self.pressed_evdev_buttons.insert(evdev_button);
        } else {
            self.pressed_evdev_buttons.remove(&evdev_button);
        }
    }

    pub(super) fn drain_release_events(&mut self) -> Vec<InputDeviceEvent> {
        let buttons = std::mem::take(&mut self.pressed_evdev_buttons);
        buttons
            .into_iter()
            .filter_map(|btn| InputDeviceEvent::mouse_button_evdev(btn, false))
            .collect()
    }
}

/// Tracks evdev keyboard keys forwarded to the headset so every held key is cleanly released.
#[derive(Clone, Debug, Default)]
pub(super) struct ForwardedKeysGuard {
    pressed_evdev_keys: BTreeSet<u16>,
}

impl ForwardedKeysGuard {
    pub(super) fn is_pressed(&self, evdev_key: u16) -> bool {
        self.pressed_evdev_keys.contains(&evdev_key)
    }

    pub(super) fn record(&mut self, evdev_key: u16, pressed: bool) {
        if pressed {
            self.pressed_evdev_keys.insert(evdev_key);
        } else {
            self.pressed_evdev_keys.remove(&evdev_key);
        }
    }

    pub(super) fn drain_release_events(&mut self) -> Vec<InputDeviceEvent> {
        let keys = std::mem::take(&mut self.pressed_evdev_keys);
        keys.into_iter()
            .map(|key| InputDeviceEvent::keyboard_uinput(key, false))
            .collect()
    }
}
