use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

use pico_protocol::input::evdev::{
    BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, BTN_TASK, KEY_A, KEY_ENTER, KEY_K,
    KEY_LEFTALT, KEY_LEFTCTRL, KEY_RIGHTALT, KEY_RIGHTCTRL,
};

use crate::desktop_input::{
    SELF_UINPUT_NAME, SELF_UINPUT_PRODUCT, SELF_UINPUT_VENDOR, snapshot_self_uinput_inodes,
};

use super::types::{
    EV_KEY, EV_REL, EVDEV_EV_BITS_BYTES, EVDEV_KEY_BITS_BYTES, EVDEV_REL_BITS_BYTES,
    EVIOCGBIT_EV_4, EVIOCGBIT_KEY_96, EVIOCGBIT_REL_4, EVIOCGID, EVIOCGKEY_96, EVIOCGNAME_256,
    EVIOCGRAB, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES, REL_X, REL_Y,
};

// =============================================================================
// 3. Evdev Device Abstraction, Capability Classification & Self-Exclusion
// =============================================================================

/// Hardware identity matching Linux `struct input_id` (`EVIOCGID`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvdevInputId {
    pub bustype: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

/// Discovered evdev node metadata & probed capabilities.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvdevDeviceInfo {
    pub path: String,
    pub st_dev: u64,
    pub st_ino: u64,
    pub id: EvdevInputId,
    pub name: String,
    pub is_mouse: bool,
    pub is_keyboard: bool,
    pub has_rel_wheel_hi_res: bool,
    pub has_rel_hwheel_hi_res: bool,
}

/// Raw Linux input event payload (`struct input_event` minus timestamp).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawEvdevEvent {
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

/// Outcome of calling `EVIOCGRAB` on a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvdevGrabResult {
    Acquired,
    /// Returned `-EBUSY`: another daemon (e.g. `keyd`) holds exclusive grab; skip silently.
    Busy,
    /// Device disconnected (`-ENODEV`).
    Disconnected,
    /// Other OS error (`errno`).
    Error(i32),
}

/// Hotplug notification from `inotify` (or injectable test channel).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvdevHotplugEvent {
    AddedOrChanged(String),
    Removed(String),
}

/// Single open evdev device handle (implemented by real Linux `OwnedFd` and test mocks).
pub trait EvdevDeviceHandle: Send {
    fn info(&self) -> &EvdevDeviceInfo;
    fn raw_fd(&self) -> Option<RawFd> {
        None
    }
    /// Non-blocking drain of pending events. Returns `Err(libc::ENODEV)` on unplug.
    fn read_events(&mut self, out: &mut Vec<RawEvdevEvent>) -> Result<(), i32>;
    /// Acquire (`grab = true`) or release (`grab = false`) exclusive `EVIOCGRAB`.
    fn set_grab(&mut self, grab: bool) -> EvdevGrabResult;
    /// Query currently pressed key/button codes via `EVIOCGKEY`.
    fn query_pressed_keys(&self) -> Result<Vec<u16>, i32>;
}

/// System abstraction for scanning and opening evdev nodes (implemented by real Linux `/dev/input`
/// in production and by deterministic in-memory mocks in tests).
pub trait EvdevSystem: Send + 'static {
    fn scan_device_paths(&mut self) -> Vec<String>;
    fn open_device(&mut self, path: &str) -> Result<Box<dyn EvdevDeviceHandle>, i32>;
    /// Optional extra `(st_dev, st_ino)` pairs to exclude (in addition to live `uinput` registry).
    fn extra_excluded_inodes(&self) -> BTreeSet<(u64, u64)> {
        BTreeSet::new()
    }
}

/// Test bit `bit` in a Linux `EVIOCGBIT` / `EVIOCGKEY` byte slice.
#[inline]
pub fn test_evdev_bit(bits: &[u8], bit: usize) -> bool {
    let byte_idx = bit / 8;
    let mask = 1u8 << (bit % 8);
    bits.get(byte_idx).is_some_and(|&b| (b & mask) != 0)
}

/// Set bit `bit` in a byte slice (helper for capability classification & tests).
#[inline]
pub fn set_evdev_bit(bits: &mut [u8], bit: usize) {
    let byte_idx = bit / 8;
    let mask = 1u8 << (bit % 8);
    if let Some(slot) = bits.get_mut(byte_idx) {
        *slot |= mask;
    }
}

/// Classify an evdev node's mouse & keyboard capabilities from `EVIOCGBIT` bitmasks.
///
/// Accurately handles standard mice, compound macro mice (e.g. Logitech G502), `keyd virtual
/// pointer`, and `keyd virtual keyboard`, while filtering out power buttons, audio jack switches,
/// consumer controls, and WMI hotkey pseudo-devices.
pub fn classify_evdev_capabilities(
    ev_bits: &[u8],
    key_bits: &[u8],
    rel_bits: &[u8],
) -> (bool, bool, bool, bool) {
    let has_ev_key = test_evdev_bit(ev_bits, usize::from(EV_KEY));
    let has_ev_rel = test_evdev_bit(ev_bits, usize::from(EV_REL));

    let has_rel_xy = has_ev_rel
        && test_evdev_bit(rel_bits, usize::from(REL_X))
        && test_evdev_bit(rel_bits, usize::from(REL_Y));
    let has_mouse_btn = has_ev_key
        && (test_evdev_bit(key_bits, BTN_LEFT as usize)
            || test_evdev_bit(key_bits, BTN_RIGHT as usize)
            || test_evdev_bit(key_bits, BTN_MIDDLE as usize)
            || test_evdev_bit(key_bits, BTN_SIDE as usize)
            || test_evdev_bit(key_bits, BTN_EXTRA as usize));
    let is_mouse = has_rel_xy && has_mouse_btn;

    let has_kbd_keys = has_ev_key
        && test_evdev_bit(key_bits, usize::from(KEY_A))
        && test_evdev_bit(key_bits, usize::from(KEY_K))
        && test_evdev_bit(key_bits, usize::from(KEY_ENTER))
        && (test_evdev_bit(key_bits, usize::from(KEY_LEFTCTRL))
            || test_evdev_bit(key_bits, usize::from(KEY_RIGHTCTRL)))
        && (test_evdev_bit(key_bits, usize::from(KEY_LEFTALT))
            || test_evdev_bit(key_bits, usize::from(KEY_RIGHTALT)));
    let is_keyboard = has_kbd_keys;

    let has_rel_wheel_hi_res =
        has_ev_rel && test_evdev_bit(rel_bits, usize::from(REL_WHEEL_HI_RES));
    let has_rel_hwheel_hi_res =
        has_ev_rel && test_evdev_bit(rel_bits, usize::from(REL_HWHEEL_HI_RES));

    (
        is_mouse,
        is_keyboard,
        has_rel_wheel_hi_res,
        has_rel_hwheel_hi_res,
    )
}

/// Dual self-virtual-device exclusion check preventing any capture loopback with
/// `DesktopInputInjector`'s `/dev/uinput` device while preserving `keyd` virtual devices.
pub fn is_self_virtual_device(
    info: &EvdevDeviceInfo,
    excluded_inodes: &BTreeSet<(u64, u64)>,
) -> bool {
    if info.st_ino != 0 && excluded_inodes.contains(&(info.st_dev, info.st_ino)) {
        return true;
    }
    if info.id.vendor == SELF_UINPUT_VENDOR && info.id.product == SELF_UINPUT_PRODUCT {
        return true;
    }
    if info.name.trim().eq_ignore_ascii_case(SELF_UINPUT_NAME) {
        return true;
    }
    false
}

#[inline]
pub(super) const fn is_evdev_mouse_button(code: u16) -> bool {
    let c = code as u32;
    c >= BTN_LEFT && c <= BTN_TASK
}

#[inline]
pub(super) const fn is_standard_keyboard_key(code: u16) -> bool {
    code >= 1 && code <= 248
}

pub(super) fn has_pressed_mouse_button(codes: &[u16]) -> bool {
    codes.iter().any(|&c| is_evdev_mouse_button(c))
}

pub(super) fn has_pressed_keyboard_key(codes: &[u16]) -> bool {
    codes.iter().any(|&c| is_standard_keyboard_key(c))
}

// =============================================================================
// 4. Real Linux `/dev/input/event*` Implementation (Zero `EVIOCGRAB` in Probe/State A)
// =============================================================================

struct RealLinuxEvdevDevice {
    fd: OwnedFd,
    info: EvdevDeviceInfo,
    grabbed: bool,
}

impl RealLinuxEvdevDevice {
    fn open(path: &str) -> Result<Self, i32> {
        let c_path = CString::new(path).map_err(|_| libc::EINVAL)?;
        // SAFETY: `c_path` is a valid NUL-terminated string; read-only non-blocking open.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        // SAFETY: `raw_fd >= 0` is newly opened and exclusively owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }

        let mut id = EvdevInputId::default();
        if unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGID, &raw mut id) } < 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::ENOTTY));
        }

        let mut name_buf = [0u8; 256];
        let name =
            if unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGNAME_256, name_buf.as_mut_ptr()) } >= 0 {
                let nul = name_buf
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(name_buf.len());
                String::from_utf8_lossy(&name_buf[..nul]).trim().to_owned()
            } else {
                String::new()
            };

        let mut ev_bits = [0u8; EVDEV_EV_BITS_BYTES];
        let mut key_bits = [0u8; EVDEV_KEY_BITS_BYTES];
        let mut rel_bits = [0u8; EVDEV_REL_BITS_BYTES];
        let _ = unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGBIT_EV_4, ev_bits.as_mut_ptr()) };
        if test_evdev_bit(&ev_bits, usize::from(EV_KEY)) {
            let _ = unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGBIT_KEY_96, key_bits.as_mut_ptr()) };
        }
        if test_evdev_bit(&ev_bits, usize::from(EV_REL)) {
            let _ = unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGBIT_REL_4, rel_bits.as_mut_ptr()) };
        }

        let (is_mouse, is_keyboard, has_rel_wheel_hi_res, has_rel_hwheel_hi_res) =
            classify_evdev_capabilities(&ev_bits, &key_bits, &rel_bits);

        Ok(Self {
            fd,
            info: EvdevDeviceInfo {
                path: path.to_owned(),
                st_dev: st.st_dev,
                st_ino: st.st_ino,
                id,
                name,
                is_mouse,
                is_keyboard,
                has_rel_wheel_hi_res,
                has_rel_hwheel_hi_res,
            },
            grabbed: false,
        })
    }
}

impl EvdevDeviceHandle for RealLinuxEvdevDevice {
    fn info(&self) -> &EvdevDeviceInfo {
        &self.info
    }

    fn raw_fd(&self) -> Option<RawFd> {
        Some(self.fd.as_raw_fd())
    }

    fn read_events(&mut self, out: &mut Vec<RawEvdevEvent>) -> Result<(), i32> {
        let mut buf = [libc::input_event {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: 0,
            code: 0,
            value: 0,
        }; 64];
        let ev_size = std::mem::size_of::<libc::input_event>();
        loop {
            // SAFETY: `buf` is a valid aligned array of `libc::input_event` on a non-blocking fd.
            let rc = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    std::mem::size_of_val(&buf),
                )
            };
            if rc > 0 {
                let count = (rc as usize) / ev_size;
                for ev in buf.iter().take(count) {
                    out.push(RawEvdevEvent {
                        type_: ev.type_,
                        code: ev.code,
                        value: ev.value,
                    });
                }
                if count < buf.len() {
                    return Ok(());
                }
            } else if rc == 0 {
                return Err(libc::ENODEV);
            } else {
                let errno = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
                    return Ok(());
                }
                if errno == libc::EINTR {
                    continue;
                }
                return Err(errno);
            }
        }
    }

    fn set_grab(&mut self, grab: bool) -> EvdevGrabResult {
        let arg: libc::c_int = i32::from(grab);
        // SAFETY: `self.fd` is an open evdev file descriptor; `EVIOCGRAB` accepts an integer 0/1.
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCGRAB, arg) };
        if rc == 0 {
            self.grabbed = grab;
            EvdevGrabResult::Acquired
        } else {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if errno == libc::EBUSY {
                EvdevGrabResult::Busy
            } else if errno == libc::ENODEV {
                self.grabbed = false;
                EvdevGrabResult::Disconnected
            } else {
                EvdevGrabResult::Error(errno)
            }
        }
    }

    fn query_pressed_keys(&self) -> Result<Vec<u16>, i32> {
        let mut bits = [0u8; EVDEV_KEY_BITS_BYTES];
        // SAFETY: `bits` is a 96-byte writable buffer matching `EVIOCGKEY(96)`.
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCGKEY_96, bits.as_mut_ptr()) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        let mut pressed = Vec::new();
        for (byte_idx, &byte) in bits.iter().enumerate() {
            if byte == 0 {
                continue;
            }
            for bit in 0..8 {
                if (byte & (1u8 << bit)) != 0 {
                    let code = (byte_idx * 8 + bit) as u16;
                    pressed.push(code);
                }
            }
        }
        Ok(pressed)
    }
}

impl Drop for RealLinuxEvdevDevice {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = unsafe { libc::ioctl(self.fd.as_raw_fd(), EVIOCGRAB, 0 as libc::c_int) };
            self.grabbed = false;
        }
    }
}

fn scan_event_paths_in_dir(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let fname = entry.file_name();
            let name_str = fname.to_str()?;
            if is_evdev_event_filename(name_str) {
                Some(entry.path().to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    paths.sort();
    paths
}

pub(super) fn is_evdev_event_filename(name: &str) -> bool {
    name.strip_prefix("event")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) struct RealLinuxEvdevSystem {
    dir: PathBuf,
}

impl RealLinuxEvdevSystem {
    pub(super) fn default_dev_input() -> Self {
        Self {
            dir: PathBuf::from("/dev/input"),
        }
    }
}

impl EvdevSystem for RealLinuxEvdevSystem {
    fn scan_device_paths(&mut self) -> Vec<String> {
        scan_event_paths_in_dir(&self.dir)
    }

    fn open_device(&mut self, path: &str) -> Result<Box<dyn EvdevDeviceHandle>, i32> {
        RealLinuxEvdevDevice::open(path).map(|dev| Box::new(dev) as Box<dyn EvdevDeviceHandle>)
    }
}

/// Pure read-only capability probe: returns `true` iff `/dev/input/event*` contains at least one
/// readable (`O_RDONLY | O_NONBLOCK`) non-self relative-pointer mouse device (`EV_REL` `REL_X`/`REL_Y`).
///
/// NEVER calls `EVIOCGRAB` and immediately closes all probed descriptors.
pub fn probe_evdev_input_capture_available() -> bool {
    let mut sys = RealLinuxEvdevSystem::default_dev_input();
    probe_evdev_input_capture_with_system(&mut sys)
}

/// Injectable read-only capability probe shared by production and isolated tests.
pub fn probe_evdev_input_capture_with_system(sys: &mut dyn EvdevSystem) -> bool {
    let mut excluded = snapshot_self_uinput_inodes();
    excluded.extend(sys.extra_excluded_inodes());
    for path in sys.scan_device_paths() {
        let Ok(dev) = sys.open_device(&path) else {
            continue;
        };
        let info = dev.info();
        if is_self_virtual_device(info, &excluded) {
            continue;
        }
        if info.is_mouse {
            return true;
        }
    }
    false
}
