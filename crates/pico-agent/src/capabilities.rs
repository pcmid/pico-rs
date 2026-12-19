mod compositor_ipc;
mod host_probe;
mod physical_display;
mod wayland_dispatch;
mod wayland_probe;

pub use compositor_ipc::{
    probe_compositor_virtual_output_ipc, probe_hyprland_virtual_output_ipc_socket,
    probe_niri_virtual_output_ipc_socket, probe_sway_virtual_output_ipc_socket,
    probe_uinput_writable, probe_uinput_writable_at,
};
pub use host_probe::{
    ParsedScreenCastPortal, parse_screencast_portal_values, probe_host_capabilities,
    probe_host_capabilities_and_gpu_name,
};
pub use physical_display::{
    PHYSICAL_DESKTOP_MAX_STREAM_FPS, PhysicalDisplayInfo, PhysicalDisplayMode,
    VIRTUAL_DESKTOP_MAX_STREAM_FPS, clamp_desktop_stream_fps, dedup_and_sort_display_modes,
    parse_drm_mode_line, probe_drm_connector_modes, probe_physical_displays,
    probe_physical_displays_from, stable_physical_display_id, stable_virtual_display_id,
};
pub use wayland_probe::{
    WaylandOutputInfo, WaylandOutputMode, WaylandProbeResult, encode_wl_message, encode_wl_string,
    probe_wayland_socket, resolve_wayland_socket_from_env,
};
pub(crate) use wayland_probe::{
    probe_wayland_display_from_env, probe_wayland_globals_on_connection, wait_for_wayland_output,
};
