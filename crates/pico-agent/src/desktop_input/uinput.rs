use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Mutex, OnceLock};

use super::types::{
    DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry, PressedInputState,
    ScrollDetentAccumulator, VIRTUAL_ABS_EXTENT, map_display_norm_to_bounding_box,
    map_norm_to_u32_extent,
};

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
            target: super::LOG_TARGET,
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
