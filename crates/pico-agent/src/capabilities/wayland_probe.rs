use std::io;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, EventQueue};

use super::wayland_dispatch::WaylandProbeState;

// =============================================================================
// 3. 标准 Wayland 线缆协议动态探测（抓屏协议、剪贴板、`wl_output` 与 `wp_drm_lease_device_v1`）
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaylandOutputMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_current: bool,
    pub is_preferred: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaylandOutputInfo {
    pub global_name: u32,
    pub name: Option<String>,
    pub description: Option<String>,
    pub make: String,
    pub model: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub transform: i32,
    pub scale: i32,
    pub logical_origin: Option<(i32, i32)>,
    pub logical_size: Option<(u32, u32)>,
    pub modes: Vec<WaylandOutputMode>,
}

impl WaylandOutputInfo {
    pub(super) fn preferred_active_mode(&self) -> Option<WaylandOutputMode> {
        let valid = |m: &&WaylandOutputMode| m.width > 0 && m.height > 0;
        self.modes
            .iter()
            .rev()
            .find(|m| m.is_current && valid(m))
            .or_else(|| self.modes.iter().rev().find(|m| m.is_preferred && valid(m)))
            .or_else(|| self.modes.iter().rev().find(valid))
            .copied()
    }
    /// Resolve exact Wayland logical geometry `(origin_x, origin_y, logical_width, logical_height)`.
    ///
    /// Prefers `zxdg_output_v1` `logical_position` / `logical_size` (which accurately represent
    /// fractional scaling such as 1.25x/1.5x and output transforms), falling back to swapping
    /// `(native_width, native_height)` on 90°/270° `wl_output::transform` and dividing by
    /// `wl_output::scale.max(1)`.
    pub fn effective_logical_geometry(
        &self,
        native_width: u32,
        native_height: u32,
    ) -> (i32, i32, u32, u32) {
        let (ox, oy) = self
            .logical_origin
            .unwrap_or((self.origin_x, self.origin_y));
        if let Some((lw, lh)) = self.logical_size
            && lw > 0
            && lh > 0
        {
            return (ox, oy, lw, lh);
        }
        let (oriented_w, oriented_h) = if matches!(self.transform, 1 | 3 | 5 | 7) {
            (native_height, native_width)
        } else {
            (native_width, native_height)
        };
        let scale = (self.scale.max(1)) as u32;
        (
            ox,
            oy,
            (oriented_w / scale).max(1),
            (oriented_h / scale).max(1),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaylandProbeResult {
    pub connected: bool,
    pub has_clipboard_protocol: bool,
    pub has_linux_dmabuf: bool,
    pub wayland_image_copy_capture: bool,
    pub wayland_wlr_screencopy: bool,
    pub wayland_virtual_pointer: bool,
    pub wayland_virtual_keyboard: bool,
    pub drm_lease_available: bool,
    pub leasable_connector_count: u32,
    pub outputs: Vec<WaylandOutputInfo>,
}

pub fn resolve_wayland_socket_from_env() -> Option<PathBuf> {
    let display = std::env::var_os("WAYLAND_DISPLAY")?;
    let display_path = PathBuf::from(&display);
    if display_path.is_absolute() {
        Some(display_path)
    } else {
        let xdg = std::env::var_os("XDG_RUNTIME_DIR")?;
        Some(PathBuf::from(xdg).join(display_path))
    }
}

pub(crate) fn probe_wayland_display_from_env() -> WaylandProbeResult {
    let Some(socket_path) = resolve_wayland_socket_from_env() else {
        return WaylandProbeResult::default();
    };
    probe_wayland_socket(&socket_path)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WaylandProbeScope {
    GlobalsOnly,
    OutputsOnly,
    Full,
}

fn dispatch_wayland_probe_until<F>(
    conn: &Connection,
    queue: &mut EventQueue<WaylandProbeState>,
    state: &mut WaylandProbeState,
    deadline: Instant,
    is_done: F,
) -> bool
where
    F: Fn(&WaylandProbeState) -> bool,
{
    loop {
        if queue.dispatch_pending(state).is_err() {
            return false;
        }
        if is_done(state) {
            return true;
        }
        if conn.flush().is_err() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd().as_raw_fd();
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&raw mut pfd, 1, remaining_ms.max(1)) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return false;
            }
            if rc == 0 {
                return false;
            }
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(ref err))
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => {
                    let _ = queue.dispatch_pending(state);
                    return is_done(state);
                }
            }
        }
    }
}

fn run_wayland_probe_on_connection(
    conn: &Connection,
    scope: WaylandProbeScope,
    timeout: Duration,
    keep_hotplug: bool,
) -> (
    EventQueue<WaylandProbeState>,
    WaylandProbeState,
    wl_registry::WlRegistry,
) {
    let mut queue = conn.new_event_queue::<WaylandProbeState>();
    let qh = queue.handle();
    let display = conn.display();
    let registry = display.get_registry(&qh, ());
    let _cb1 = display.sync(&qh, 1u8);
    let mut state = WaylandProbeState::new(scope);
    let deadline = Instant::now() + timeout;

    if !dispatch_wayland_probe_until(conn, &mut queue, &mut state, deadline, |s| {
        s.sync_stage_done >= 1
    }) {
        return (queue, state, registry);
    }

    if keep_hotplug {
        state.live_hotplug = true;
    }
    let bound_any = state.bind_initial_targets(&registry, &qh);
    if bound_any {
        let _cb2 = display.sync(&qh, 2u8);
        let _ = dispatch_wayland_probe_until(conn, &mut queue, &mut state, deadline, |s| {
            s.sync_stage_done >= 2
        });
    }
    (queue, state, registry)
}

/// 在已建立的 `wayland_client::Connection` 上只读探测协议支持标志（不 bind 任何对象，可供后续抓屏会话直接复用同一条连接）。
pub(crate) fn probe_wayland_globals_on_connection(conn: &Connection) -> WaylandProbeResult {
    let (_queue, mut state, _registry) = run_wayland_probe_on_connection(
        conn,
        WaylandProbeScope::GlobalsOnly,
        Duration::from_millis(500),
        false,
    );
    state.finalize_result()
}

pub fn probe_wayland_socket(socket_path: &Path) -> WaylandProbeResult {
    probe_wayland_socket_scoped(socket_path, WaylandProbeScope::Full)
}

pub(super) fn probe_wayland_socket_scoped(
    socket_path: &Path,
    scope: WaylandProbeScope,
) -> WaylandProbeResult {
    let Ok(stream) = UnixStream::connect(socket_path) else {
        return WaylandProbeResult::default();
    };
    let Ok(conn) = Connection::from_socket(stream) else {
        return WaylandProbeResult::default();
    };
    let (_queue, mut state, _registry) =
        run_wayland_probe_on_connection(&conn, scope, Duration::from_millis(500), false);
    state.finalize_result()
}

fn find_ready_output_in_state(
    state: &WaylandProbeState,
    expected_name: &str,
) -> Option<(WaylandOutputInfo, WaylandOutputMode)> {
    let tracked = state
        .outputs
        .values()
        .find(|o| o.wl_done && o.info.name.as_deref() == Some(expected_name))?;
    let mode = tracked.info.preferred_active_mode()?;
    Some((tracked.info.clone(), mode))
}

/// 单连接事件驱动等待目标 Wayland `wl_output` 上线并具备有效显示模式（零循环新建/关闭短连接轮询）。
pub(crate) fn wait_for_wayland_output(
    socket_path: &Path,
    expected_name: &str,
    timeout: Duration,
) -> Result<(WaylandOutputInfo, WaylandOutputMode), String> {
    let deadline = Instant::now() + timeout;
    let stream = UnixStream::connect(socket_path).map_err(|e| {
        format!(
            "failed to connect Wayland socket '{}' while waiting for '{}': {e}",
            socket_path.display(),
            expected_name
        )
    })?;
    let conn = Connection::from_socket(stream).map_err(|e| {
        format!(
            "failed to initialize Wayland connection on '{}' while waiting for '{}': {e}",
            socket_path.display(),
            expected_name
        )
    })?;

    let initial_budget = deadline.saturating_duration_since(Instant::now());
    let (mut queue, mut state, _registry) = run_wayland_probe_on_connection(
        &conn,
        WaylandProbeScope::OutputsOnly,
        initial_budget,
        true,
    );

    if let Some(found) = find_ready_output_in_state(&state, expected_name) {
        return Ok(found);
    }

    if dispatch_wayland_probe_until(&conn, &mut queue, &mut state, deadline, |s| {
        find_ready_output_in_state(s, expected_name).is_some()
    }) && let Some(found) = find_ready_output_in_state(&state, expected_name)
    {
        return Ok(found);
    }

    Err(format!(
        "timed out after {:?} waiting for Wayland wl_output '{}' to become ready",
        timeout, expected_name
    ))
}

pub fn encode_wl_message(dst: &mut Vec<u8>, obj_id: u32, opcode: u16, payload: &[u8]) {
    let total_size = (8 + payload.len()) as u16;
    let size_and_op = (u32::from(total_size) << 16) | u32::from(opcode);
    dst.extend_from_slice(&obj_id.to_ne_bytes());
    dst.extend_from_slice(&size_and_op.to_ne_bytes());
    dst.extend_from_slice(payload);
}

pub fn encode_wl_string(dst: &mut Vec<u8>, s: &str) {
    let len_with_nul = (s.len() + 1) as u32;
    dst.extend_from_slice(&len_with_nul.to_ne_bytes());
    dst.extend_from_slice(s.as_bytes());
    dst.push(0);
    while !dst.len().is_multiple_of(4) {
        dst.push(0);
    }
}
