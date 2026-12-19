use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::io::RawFd;
use std::sync::{Arc, Mutex};

use pico_agent::host_input_capture::{
    EV_KEY, EV_REL, EV_SYN, EvdevDeviceHandle, EvdevDeviceInfo, EvdevGrabResult, EvdevInputId,
    EvdevSystem, HostInputCaptureEvent, HostInputEventSink, REL_X, REL_Y, RawEvdevEvent,
    SYN_REPORT,
};

// =============================================================================
// Shared Injectable In-Memory Evdev Fakes (Zero Real /dev/input Access!)
// =============================================================================

#[derive(Default)]
pub(crate) struct FakeDeviceState {
    pub(crate) pending_events: VecDeque<RawEvdevEvent>,
    pub(crate) pressed_keys: Vec<u16>,
    pub(crate) grabbed: bool,
    pub(crate) grab_calls: Vec<bool>,
    pub(crate) busy_on_grab: bool,
    pub(crate) disconnect_on_read: bool,
}

pub(crate) struct FakeEvdevHandle {
    info: EvdevDeviceInfo,
    state: Arc<Mutex<FakeDeviceState>>,
}

impl EvdevDeviceHandle for FakeEvdevHandle {
    fn info(&self) -> &EvdevDeviceInfo {
        &self.info
    }

    fn raw_fd(&self) -> Option<RawFd> {
        None
    }

    fn read_events(&mut self, out: &mut Vec<RawEvdevEvent>) -> Result<(), i32> {
        let mut g = self.state.lock().unwrap();
        if g.disconnect_on_read {
            return Err(libc::ENODEV);
        }
        while let Some(ev) = g.pending_events.pop_front() {
            out.push(ev);
        }
        Ok(())
    }

    fn set_grab(&mut self, grab: bool) -> EvdevGrabResult {
        let mut g = self.state.lock().unwrap();
        g.grab_calls.push(grab);
        if grab && g.busy_on_grab {
            return EvdevGrabResult::Busy;
        }
        g.grabbed = grab;
        EvdevGrabResult::Acquired
    }

    fn query_pressed_keys(&self) -> Result<Vec<u16>, i32> {
        let g = self.state.lock().unwrap();
        if g.disconnect_on_read {
            return Err(libc::ENODEV);
        }
        Ok(g.pressed_keys.clone())
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeEvdevRegistry {
    inner: Arc<Mutex<FakeEvdevRegistryInner>>,
}

pub(crate) type FakeDeviceEntry = Result<(EvdevDeviceInfo, Arc<Mutex<FakeDeviceState>>), i32>;

#[derive(Default)]
pub(crate) struct FakeEvdevRegistryInner {
    devices: BTreeMap<String, FakeDeviceEntry>,
    extra_excluded_inodes: Vec<(u64, u64)>,
}

impl FakeEvdevRegistry {
    pub(crate) fn add_device(&self, info: EvdevDeviceInfo) -> Arc<Mutex<FakeDeviceState>> {
        let state = Arc::new(Mutex::new(FakeDeviceState::default()));
        self.inner
            .lock()
            .unwrap()
            .devices
            .insert(info.path.clone(), Ok((info, Arc::clone(&state))));
        state
    }

    pub(crate) fn add_error_device(&self, path: &str, errno: i32) {
        self.inner
            .lock()
            .unwrap()
            .devices
            .insert(path.to_owned(), Err(errno));
    }

    pub(crate) fn exclude_inode(&self, st_dev: u64, st_ino: u64) {
        self.inner
            .lock()
            .unwrap()
            .extra_excluded_inodes
            .push((st_dev, st_ino));
    }

    pub(crate) fn remove_device(&self, path: &str) {
        self.inner.lock().unwrap().devices.remove(path);
    }
}

pub(crate) struct FakeEvdevSystem {
    pub(crate) registry: FakeEvdevRegistry,
}

impl EvdevSystem for FakeEvdevSystem {
    fn scan_device_paths(&mut self) -> Vec<String> {
        self.registry
            .inner
            .lock()
            .unwrap()
            .devices
            .keys()
            .cloned()
            .collect()
    }

    fn open_device(&mut self, path: &str) -> Result<Box<dyn EvdevDeviceHandle>, i32> {
        let guard = self.registry.inner.lock().unwrap();
        match guard.devices.get(path) {
            Some(Ok((info, state))) => Ok(Box::new(FakeEvdevHandle {
                info: info.clone(),
                state: Arc::clone(state),
            })),
            Some(Err(errno)) => Err(*errno),
            None => Err(libc::ENOENT),
        }
    }

    fn extra_excluded_inodes(&self) -> BTreeSet<(u64, u64)> {
        self.registry
            .inner
            .lock()
            .unwrap()
            .extra_excluded_inodes
            .iter()
            .copied()
            .collect()
    }
}

#[derive(Clone, Default)]
pub(crate) struct VecEventSink {
    pub(crate) events: Arc<Mutex<Vec<HostInputCaptureEvent>>>,
}

impl VecEventSink {
    pub(crate) fn drain(&self) -> Vec<HostInputCaptureEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl HostInputEventSink for VecEventSink {
    fn emit(&self, event: HostInputCaptureEvent) {
        self.events.lock().unwrap().push(event);
    }
}

pub(crate) fn make_mouse_info(
    path: &str,
    name: &str,
    bustype: u16,
    vendor: u16,
    product: u16,
    st_ino: u64,
    hi_res: bool,
) -> EvdevDeviceInfo {
    EvdevDeviceInfo {
        path: path.to_owned(),
        name: name.to_owned(),
        id: EvdevInputId {
            bustype,
            vendor,
            product,
            version: 1,
        },
        st_dev: 7,
        st_ino,
        is_mouse: true,
        is_keyboard: false,
        has_rel_wheel_hi_res: hi_res,
        has_rel_hwheel_hi_res: hi_res,
    }
}

pub(crate) fn make_kbd_info(
    path: &str,
    name: &str,
    bustype: u16,
    vendor: u16,
    product: u16,
    st_ino: u64,
) -> EvdevDeviceInfo {
    EvdevDeviceInfo {
        path: path.to_owned(),
        name: name.to_owned(),
        id: EvdevInputId {
            bustype,
            vendor,
            product,
            version: 1,
        },
        st_dev: 7,
        st_ino,
        is_mouse: false,
        is_keyboard: true,
        has_rel_wheel_hi_res: false,
        has_rel_hwheel_hi_res: false,
    }
}

pub(crate) fn push_rel_syn(dev: &Arc<Mutex<FakeDeviceState>>, dx: i32, dy: i32) {
    let mut g = dev.lock().unwrap();
    if dx != 0 {
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_X,
            value: dx,
        });
    }
    if dy != 0 {
        g.pending_events.push_back(RawEvdevEvent {
            type_: EV_REL,
            code: REL_Y,
            value: dy,
        });
    }
    g.pending_events.push_back(RawEvdevEvent {
        type_: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    });
}

pub(crate) fn push_key_syn(dev: &Arc<Mutex<FakeDeviceState>>, code: u16, pressed: bool) {
    let mut g = dev.lock().unwrap();
    if pressed {
        if !g.pressed_keys.contains(&code) {
            g.pressed_keys.push(code);
        }
    } else {
        g.pressed_keys.retain(|k| *k != code);
    }
    g.pending_events.push_back(RawEvdevEvent {
        type_: EV_KEY,
        code,
        value: i32::from(pressed),
    });
    g.pending_events.push_back(RawEvdevEvent {
        type_: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    });
}

pub(crate) fn set_bit(bits: &mut [u8], code: usize) {
    bits[code / 8] |= 1u8 << (code % 8);
}
