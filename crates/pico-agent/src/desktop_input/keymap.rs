use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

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
    <I166> = 166; <I167> = 167;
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
    key <I166> { [ XF86Back ] };
    key <I167> { [ XF86Forward ] };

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

pub(super) fn create_memfd_with_keymap(keymap: &str) -> Result<(OwnedFd, u32), String> {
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
