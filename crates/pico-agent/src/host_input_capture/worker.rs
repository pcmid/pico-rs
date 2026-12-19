use std::ffi::{CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::engine::EvdevCaptureEngine;
use super::evdev::{EvdevHotplugEvent, RealLinuxEvdevSystem, is_evdev_event_filename};
use super::types::{
    CustomHostCaptureBackend, DisplayRect, HostCaptureDeactivateReason, HostInputCaptureCommand,
    HostInputCaptureEvent, HostInputCaptureTier, HostInputEventSink, SharedCursorPosition,
};

// =============================================================================
// 6. Real Linux `poll(2)` + `inotify(7)` + `eventfd(2)` Worker Loop
// =============================================================================

struct WakeEventFd {
    fd: OwnedFd,
}

impl WakeEventFd {
    fn new() -> Result<Self, String> {
        // SAFETY: `eventfd` creates a standard non-blocking CLOEXEC event descriptor.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(format!(
                "eventfd() failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `raw >= 0` is exclusively owned here.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    fn signal(&self) {
        let one: u64 = 1;
        // SAFETY: writes an 8-byte counter increment to our owned eventfd.
        let _ = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                (&raw const one).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
    }

    fn drain(&self) {
        let mut buf: u64 = 0;
        // SAFETY: drains the 8-byte counter from our non-blocking eventfd.
        let _ = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                (&raw mut buf).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
    }

    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

struct DevInputInotify {
    fd: OwnedFd,
    dir: PathBuf,
}

impl DevInputInotify {
    fn open(dir: &Path) -> Option<Self> {
        // SAFETY: standard non-blocking CLOEXEC inotify instance.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw >= 0` is exclusively owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let c_dir = CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mask = libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_MOVED_TO | libc::IN_DELETE;
        // SAFETY: `c_dir` is a valid NUL-terminated path and `fd` is a valid inotify fd.
        let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c_dir.as_ptr(), mask) };
        if wd < 0 {
            return None;
        }
        Some(Self {
            fd,
            dir: dir.to_path_buf(),
        })
    }

    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn read_events(&self) -> Vec<EvdevHotplugEvent> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let hdr_size = std::mem::size_of::<libc::inotify_event>();
        loop {
            // SAFETY: non-blocking read into stack buffer from valid inotify fd.
            let rc = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if rc <= 0 {
                break;
            }
            let total = rc as usize;
            let mut offset = 0usize;
            while offset + hdr_size <= total {
                // SAFETY: `buf[offset..offset + hdr_size]` is valid initialized bytes.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
                let name_len = ev.len as usize;
                let next_offset = offset.saturating_add(hdr_size).saturating_add(name_len);
                if next_offset > total {
                    break;
                }
                if name_len > 0 {
                    let name_bytes = &buf[offset + hdr_size..offset + hdr_size + name_len];
                    let nul = name_bytes
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(name_bytes.len());
                    let os_name = OsStr::from_bytes(&name_bytes[..nul]);
                    if let Some(name_str) = os_name.to_str()
                        && is_evdev_event_filename(name_str)
                    {
                        let full = self.dir.join(name_str).to_string_lossy().into_owned();
                        if (ev.mask & libc::IN_DELETE) != 0 {
                            out.push(EvdevHotplugEvent::Removed(full));
                        } else if (ev.mask
                            & (libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_MOVED_TO))
                            != 0
                        {
                            out.push(EvdevHotplugEvent::AddedOrChanged(full));
                        }
                    }
                }
                offset = next_offset;
            }
        }
        out
    }
}

fn run_linux_evdev_worker(
    mut engine: EvdevCaptureEngine,
    cmd_rx: Receiver<HostInputCaptureCommand>,
    wake: Arc<WakeEventFd>,
    sink: Arc<dyn HostInputEventSink>,
) {
    let inotify = DevInputInotify::open(Path::new("/dev/input"));
    engine.initial_scan(sink.as_ref());

    let mut poll_fds: Vec<libc::pollfd> = Vec::with_capacity(32);
    let mut polled_paths: Vec<String> = Vec::with_capacity(32);

    loop {
        // 1. Drain any pending commands from DaemonCore first.
        while let Ok(cmd) = cmd_rx.try_recv() {
            if engine.handle_command(cmd, Instant::now(), sink.as_ref()) {
                return;
            }
        }

        // 2. Build pollfd set: [0] = wake_eventfd, optional [1] = inotify_fd, [..] = open evdev fds.
        poll_fds.clear();
        polled_paths.clear();
        poll_fds.push(libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let inotify_idx = inotify.as_ref().map(|ino| {
            let idx = poll_fds.len();
            poll_fds.push(libc::pollfd {
                fd: ino.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });
        let dev_start_idx = poll_fds.len();
        for (path, dev) in &engine.devices {
            if let Some(fd) = dev.handle.raw_fd() {
                poll_fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                polled_paths.push(path.clone());
            }
        }

        // SAFETY: `poll_fds` contains valid open file descriptors owned by this thread or `wake`.
        let rc = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as libc::nfds_t, 500) };
        if rc < 0 {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if errno == libc::EINTR {
                continue;
            }
            tracing::warn!(target: super::LOG_TARGET, errno, "evdev poll() error; sleeping briefly");
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if rc == 0 {
            continue;
        }

        if (poll_fds[0].revents & libc::POLLIN) != 0 {
            wake.drain();
            while let Ok(cmd) = cmd_rx.try_recv() {
                if engine.handle_command(cmd, Instant::now(), sink.as_ref()) {
                    return;
                }
            }
        }

        if let Some(idx) = inotify_idx
            && (poll_fds[idx].revents & libc::POLLIN) != 0
            && let Some(ino) = inotify.as_ref()
        {
            for hp in ino.read_events() {
                engine.handle_hotplug(hp, sink.as_ref());
            }
        }

        let now = Instant::now();
        for (offset, path) in polled_paths.iter().enumerate() {
            let revents = poll_fds[dev_start_idx + offset].revents;
            if revents == 0 {
                continue;
            }
            if (revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                && (revents & libc::POLLIN) == 0
            {
                if engine.remove_device(path, sink.as_ref()) {
                    engine.reconcile_grabs(sink.as_ref());
                    engine.notify_readiness_if_changed(sink.as_ref());
                }
                continue;
            }
            engine.poll_device(path, now, sink.as_ref());
        }
    }
}

fn run_custom_capture_worker(
    mut backend: Box<dyn CustomHostCaptureBackend>,
    cmd_rx: Receiver<HostInputCaptureCommand>,
    sink: Arc<dyn HostInputEventSink>,
) {
    backend.on_attach_sink(Arc::clone(&sink));
    sink.emit(HostInputCaptureEvent::BackendReady {
        tier: HostInputCaptureTier::Custom,
        backend_name: backend.backend_name(),
    });
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            HostInputCaptureCommand::ConfigureEdgePush { enabled } => {
                backend.on_configure_edge_push(enabled);
            }
            HostInputCaptureCommand::UpdateDisplayLayout(displays) => {
                backend.on_update_display_layout(&displays);
            }
            HostInputCaptureCommand::EnterPch { keyboard_forward } => {
                backend.on_enter_pch(keyboard_forward, sink.as_ref());
            }
            HostInputCaptureCommand::SetKeyboardForward(forward) => {
                backend.on_set_keyboard_forward(forward, sink.as_ref());
            }
            HostInputCaptureCommand::ExitPch {
                remote_initiated,
                reason,
            } => {
                backend.on_exit_pch(remote_initiated, reason, sink.as_ref());
            }
            HostInputCaptureCommand::Shutdown => {
                backend.on_shutdown();
                break;
            }
        }
    }
}

// =============================================================================
// 7. Public Worker Handle Owned by `DaemonCore` (`HostInputCapture`)
// =============================================================================

/// Non-blocking handle owned by `DaemonCore` controlling the dedicated `evdev` capture thread.
pub struct HostInputCapture {
    cmd_tx: Option<Sender<HostInputCaptureCommand>>,
    wake: Option<Arc<WakeEventFd>>,
    cursor_position: SharedCursorPosition,
    worker: Option<JoinHandle<()>>,
}

impl HostInputCapture {
    /// Production constructor: spawns the dedicated Linux `evdev` capture worker thread.
    /// Never acquires `EVIOCGRAB` until `EnterPch` or sustained outer-edge push occurs.
    pub fn spawn_auto(
        sink: Arc<dyn HostInputEventSink>,
        cursor_position: SharedCursorPosition,
    ) -> Result<Self, String> {
        let wake = Arc::new(WakeEventFd::new()?);
        let (cmd_tx, cmd_rx) = mpsc::channel::<HostInputCaptureCommand>();
        let engine = EvdevCaptureEngine::new(
            Box::new(RealLinuxEvdevSystem::default_dev_input()),
            cursor_position.clone(),
        );
        let wake_bg = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("pico-evdev-cap".to_owned())
            .spawn(move || {
                run_linux_evdev_worker(engine, cmd_rx, wake_bg, sink);
            })
            .map_err(|e| format!("failed to spawn Linux evdev capture worker: {e}"))?;
        Ok(Self {
            cmd_tx: Some(cmd_tx),
            wake: Some(wake),
            cursor_position,
            worker: Some(worker),
        })
    }

    /// Test/integration constructor accepting a custom mock backend (zero real `/dev/input` I/O).
    pub fn spawn_custom(
        backend: Box<dyn CustomHostCaptureBackend>,
        sink: Arc<dyn HostInputEventSink>,
    ) -> Result<Self, String> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<HostInputCaptureCommand>();
        let cursor_position = SharedCursorPosition::new();
        let worker = thread::Builder::new()
            .name("pico-evdev-mock".to_owned())
            .spawn(move || {
                run_custom_capture_worker(backend, cmd_rx, sink);
            })
            .map_err(|e| format!("failed to spawn custom host input capture worker: {e}"))?;
        Ok(Self {
            cmd_tx: Some(cmd_tx),
            wake: None,
            cursor_position,
            worker: Some(worker),
        })
    }

    pub fn cursor_position_handle(&self) -> SharedCursorPosition {
        self.cursor_position.clone()
    }

    fn send(&self, cmd: HostInputCaptureCommand) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(cmd);
        }
        if let Some(wake) = &self.wake {
            wake.signal();
        }
    }

    pub fn configure_edge_push(&self, enabled: bool) {
        self.send(HostInputCaptureCommand::ConfigureEdgePush { enabled });
    }

    pub fn update_display_layout(&self, displays: Vec<DisplayRect>) {
        self.send(HostInputCaptureCommand::UpdateDisplayLayout(displays));
    }

    pub fn enter_pch(&self, keyboard_forward: bool) {
        self.send(HostInputCaptureCommand::EnterPch { keyboard_forward });
    }

    pub fn set_keyboard_forward(&self, forward: bool) {
        self.send(HostInputCaptureCommand::SetKeyboardForward(forward));
    }

    pub fn exit_pch(&self, remote_initiated: bool, reason: HostCaptureDeactivateReason) {
        self.send(HostInputCaptureCommand::ExitPch {
            remote_initiated,
            reason,
        });
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(HostInputCaptureCommand::Shutdown);
        }
        if let Some(wake) = &self.wake {
            wake.signal();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HostInputCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}
