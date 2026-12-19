use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::portal::PortalRemoteDesktopBackend;
use super::types::{DesktopInputBackend, DesktopInputCommand, DisplayTargetGeometry};
use super::uinput::UinputDesktopInputBackend;
use super::wayland::WaylandVirtualInputBackend;

/// Commands that initiate presses or pointer motion older than this threshold (e.g. queued while
/// blocked waiting on an interactive Portal authorization prompt) are discarded so stale clicks
/// or key presses never fire seconds later; releases, `ReleaseAll`, display updates, and shutdown
/// are always preserved.
pub(super) const DEFAULT_STALE_INPUT_AGE: Duration = Duration::from_secs(3);

// =============================================================================
// Auto-selecting non-blocking worker facade (`DesktopInputInjector`)
// =============================================================================

pub(super) fn open_best_system_backend(
    portal_restore_token: &mut Option<String>,
    cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<Box<dyn DesktopInputBackend>, String> {
    let mut errors = Vec::new();

    match WaylandVirtualInputBackend::connect_env() {
        Ok(wl) => return Ok(Box::new(wl)),
        Err(err) => {
            tracing::trace!(target: super::LOG_TARGET, reason = %err, "Tier 1 Wayland virtual input unavailable");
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
            tracing::trace!(target: super::LOG_TARGET, reason = %err, "Tier 2 RemoteDesktop Portal unavailable");
            errors.push(format!("Tier2(Portal): {err}"));
        }
    }

    match UinputDesktopInputBackend::open_default() {
        Ok(uinput) => return Ok(Box::new(uinput)),
        Err(err) => {
            tracing::trace!(target: super::LOG_TARGET, reason = %err, "Tier 3 /dev/uinput unavailable");
            errors.push(format!("Tier3(uinput): {err}"));
        }
    }

    Err(errors.join("; "))
}

pub(super) enum WorkerBackendSlot {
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
                                target: super::LOG_TARGET,
                                tier = ?opened.tier(),
                                "activated desktop input injection backend"
                            );
                            *backend = Some(opened);
                            *last_failed_at = None;
                        }
                        Err(err) => {
                            tracing::warn!(
                                target: super::LOG_TARGET,
                                "no desktop input injection backend available; retry in 5s"
                            );
                            tracing::trace!(target: super::LOG_TARGET, detail = %err, "desktop input backend probe details");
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

pub(super) struct InputWorkerQueue {
    state: Mutex<InputQueueState>,
    condvar: Condvar,
}

impl InputWorkerQueue {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(InputQueueState::default()),
            condvar: Condvar::new(),
        }
    }

    pub(super) fn push(&self, cmd: DesktopInputCommand, droppable: bool) {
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

    pub(super) fn request_shutdown(&self) {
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

pub(super) fn run_input_worker(
    mut slot: WorkerBackendSlot,
    queue: Arc<InputWorkerQueue>,
    stale_max_age: Duration,
) {
    let mut cached_displays: Vec<DisplayTargetGeometry> = Vec::new();
    while let Some(QueuedInputCommand { cmd, enqueued_at }) = queue.pop_next() {
        if is_stale_input_command(&cmd, enqueued_at, stale_max_age) {
            tracing::trace!(
                target: super::LOG_TARGET,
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
                    tracing::warn!(target: super::LOG_TARGET, "failed to release pressed desktop input state");
                    tracing::trace!(target: super::LOG_TARGET, detail = %err, "release_all backend error");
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
                            target: super::LOG_TARGET,
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale MotionAbsolute after backend open"
                        );
                        continue;
                    }
                    if !cached_displays.is_empty() {
                        backend.update_displays(&cached_displays);
                    }
                    if let Err(err) = backend.motion_absolute(&display_id, norm_x, norm_y) {
                        tracing::trace!(target: super::LOG_TARGET, detail = %err, "motion_absolute injection failed");
                    }
                }
            }
            DesktopInputCommand::MotionRelative { dx, dy } => {
                if let Some(backend) = slot.get_or_open() {
                    if enqueued_at.elapsed() > stale_max_age {
                        tracing::trace!(
                            target: super::LOG_TARGET,
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale MotionRelative after backend open"
                        );
                        continue;
                    }
                    if let Err(err) = backend.motion_relative(dx, dy) {
                        tracing::trace!(target: super::LOG_TARGET, detail = %err, "motion_relative injection failed");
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
                            target: super::LOG_TARGET,
                            evdev_button,
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale PointerButton press after backend open"
                        );
                        continue;
                    }
                    if let Err(err) = backend.pointer_button(evdev_button, pressed) {
                        tracing::trace!(
                            target: super::LOG_TARGET,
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
                            target: super::LOG_TARGET,
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale PointerScroll after backend open"
                        );
                        continue;
                    }
                    if let Err(err) = backend.pointer_scroll(dx, dy) {
                        tracing::trace!(target: super::LOG_TARGET, dx, dy, detail = %err, "pointer_scroll injection failed");
                    }
                }
            }
            DesktopInputCommand::Key { evdev_key, pressed } => {
                if let Some(backend) = slot.get_or_open() {
                    if pressed && enqueued_at.elapsed() > stale_max_age {
                        tracing::trace!(
                            target: super::LOG_TARGET,
                            evdev_key,
                            age_ms = enqueued_at.elapsed().as_millis() as u64,
                            "discarding stale Key press after backend open"
                        );
                        continue;
                    }
                    if let Err(err) = backend.key(evdev_key, pressed) {
                        tracing::trace!(target: super::LOG_TARGET, evdev_key, pressed, detail = %err, "key injection failed");
                    }
                }
            }
        }
    }
    if let Some(backend) = slot.get_open_only() {
        let _ = backend.release_all();
    }
}
