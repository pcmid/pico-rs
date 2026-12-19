use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pico_agent::desktop_input::{DesktopInputBackend, DesktopInputTier, DisplayTargetGeometry};

#[derive(Debug, Default)]
pub(crate) struct RecordedWaylandInputOps {
    pub(crate) created_default_ptr_id: Option<u32>,
    pub(crate) created_output_ptr_id: Option<u32>,
    pub(crate) created_vkbd_id: Option<u32>,
    pub(crate) keymap_text: Option<String>,
    pub(crate) motion_abs: Vec<(u32, u32, u32, u32, u32)>,
    pub(crate) buttons: Vec<(u32, u32, u32)>,
    pub(crate) axis_sources: Vec<u32>,
    pub(crate) axis_events: Vec<(u32, f64, Option<i32>)>,
    pub(crate) frames: usize,
    pub(crate) keys: Vec<(u32, u32)>,
    pub(crate) modifiers: Vec<(u32, u32, u32, u32)>,
}

pub(crate) fn recv_wl_chunk_with_fds(
    stream: &UnixStream,
    out_bytes: &mut Vec<u8>,
    out_fds: &mut Vec<OwnedFd>,
) -> bool {
    let mut tmp = [0u8; 4096];
    let mut cmsg_space = [0u64; 32];
    let mut iov = libc::iovec {
        iov_base: tmp.as_mut_ptr().cast(),
        iov_len: tmp.len(),
    };
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &raw mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cmsg_space.as_mut_ptr().cast();
    hdr.msg_controllen = std::mem::size_of_val(&cmsg_space);

    let rc = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut hdr, libc::MSG_CMSG_CLOEXEC) };
    if rc <= 0 {
        return false;
    }
    out_bytes.extend_from_slice(&tmp[..rc as usize]);

    unsafe {
        let base_len = libc::CMSG_LEN(0) as usize;
        let mut cmsg = libc::CMSG_FIRSTHDR(&hdr);
        while !cmsg.is_null() {
            let r = &*cmsg;
            if r.cmsg_level == libc::SOL_SOCKET
                && r.cmsg_type == libc::SCM_RIGHTS
                && r.cmsg_len >= base_len
            {
                let count = (r.cmsg_len - base_len) / std::mem::size_of::<RawFd>();
                let ptr = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..count {
                    let raw = std::ptr::read_unaligned(ptr.add(i));
                    if raw >= 0 {
                        out_fds.push(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
        }
    }
    true
}

pub(crate) fn read_wl_u32(slice: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(slice[off..off + 4].try_into().unwrap())
}

pub(crate) fn read_wl_i32(slice: &[u8], off: usize) -> i32 {
    i32::from_ne_bytes(slice[off..off + 4].try_into().unwrap())
}

pub(crate) fn read_wl_fixed(slice: &[u8], off: usize) -> f64 {
    f64::from(read_wl_i32(slice, off)) / 256.0
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MockInputEvent {
    Displays(usize),
    MotionAbs(String, i32, i32),
    MotionRel(i32, i32),
    Button(u32, bool),
    Scroll(i32, i32),
    Key(u16, bool),
    ReleaseAll,
}

pub(crate) struct RecordingInputBackend {
    pub(crate) log: Arc<Mutex<Vec<MockInputEvent>>>,
}

impl DesktopInputBackend for RecordingInputBackend {
    fn tier(&self) -> DesktopInputTier {
        DesktopInputTier::Custom
    }
    fn update_displays(&mut self, displays: &[DisplayTargetGeometry]) {
        self.log
            .lock()
            .unwrap()
            .push(MockInputEvent::Displays(displays.len()));
    }
    fn motion_absolute(
        &mut self,
        display_id: &str,
        norm_x: f32,
        norm_y: f32,
    ) -> Result<(), String> {
        self.log.lock().unwrap().push(MockInputEvent::MotionAbs(
            display_id.to_owned(),
            (norm_x * 1000.0).round() as i32,
            (norm_y * 1000.0).round() as i32,
        ));
        Ok(())
    }
    fn motion_relative(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.log.lock().unwrap().push(MockInputEvent::MotionRel(
            dx.round() as i32,
            dy.round() as i32,
        ));
        Ok(())
    }
    fn pointer_button(&mut self, evdev_button: u32, pressed: bool) -> Result<(), String> {
        self.log
            .lock()
            .unwrap()
            .push(MockInputEvent::Button(evdev_button, pressed));
        Ok(())
    }
    fn pointer_scroll(&mut self, dx: f32, dy: f32) -> Result<(), String> {
        self.log
            .lock()
            .unwrap()
            .push(MockInputEvent::Scroll(dx.round() as i32, dy.round() as i32));
        Ok(())
    }
    fn key(&mut self, evdev_key: u16, pressed: bool) -> Result<(), String> {
        self.log
            .lock()
            .unwrap()
            .push(MockInputEvent::Key(evdev_key, pressed));
        Ok(())
    }
    fn release_all(&mut self) -> Result<(), String> {
        self.log.lock().unwrap().push(MockInputEvent::ReleaseAll);
        Ok(())
    }
}

pub(crate) fn wait_for_log_condition<F>(log: &Arc<Mutex<Vec<MockInputEvent>>>, pred: F)
where
    F: Fn(&[MockInputEvent]) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if pred(&log.lock().unwrap()) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for mock input backend events: {:?}",
        log.lock().unwrap()
    );
}

pub(crate) struct IsolatedRdDbusDaemon {
    child: Child,
    pub(crate) address: String,
}

impl IsolatedRdDbusDaemon {
    pub(crate) fn start(dir: &Path) -> Option<Self> {
        let sock_path = dir.join("rd_portal_dbus.sock");
        let addr = format!("unix:path={}", sock_path.display());
        let cfg_path = dir.join("rd_dbus.conf");
        let conf = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{addr}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
    <allow send_type="method_call"/>
    <allow send_type="signal"/>
    <allow send_type="method_return"/>
    <allow send_type="error"/>
  </policy>
</busconfig>
"#
        );
        fs::write(&cfg_path, conf).ok()?;
        let child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", cfg_path.display()))
            .arg("--nofork")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if sock_path.exists() {
                return Some(Self {
                    child,
                    address: addr,
                });
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for IsolatedRdDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
