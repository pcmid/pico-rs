use std::ffi::CStr;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Read-only write-permission probe for `/dev/uinput` (`access(W_OK)`).
/// Never opens `/dev/uinput` or creates a virtual device during capability probing.
pub fn probe_uinput_writable() -> bool {
    probe_uinput_writable_at(c"/dev/uinput")
}

/// Read-only write-permission probe for an injectable path (shared by runtime & tests).
pub fn probe_uinput_writable_at(path: &CStr) -> bool {
    // SAFETY: `path` is a valid NUL-terminated C string; `access()` performs a read-only check.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// Probes unprivileged compositor virtual-output IPCs when running under Wayland.
///
/// Only verifies real compositor IPCs that support standard dynamic virtual outputs:
/// - Hyprland IPC socket (`HYPRLAND_INSTANCE_SIGNATURE`) via read-only `j/monitors` query;
/// - Sway i3-ipc socket (`SWAYSOCK`) via read-only `GET_VERSION` query confirming `sway`;
/// - `NIRI_SOCKET` is explicitly NOT treated as virtual-output capable unless a real virtual
///   output capability exists (niri 26.04 does not support virtual outputs).
///
/// Disconnected physical DRM connectors are never counted as virtual displays.
pub fn probe_compositor_virtual_output_ipc(wayland_connected: bool) -> bool {
    if !wayland_connected {
        return false;
    }

    if let Some(sig) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
        && let Some(sig_str) = sig.to_str()
        && !sig_str.is_empty()
        && !sig_str.contains('/')
        && !sig_str.contains('\\')
        && !sig_str.contains("..")
        && !sig_str.contains('\0')
    {
        let mut candidates = Vec::new();
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
            && !xdg.is_empty()
        {
            candidates.push(
                PathBuf::from(xdg)
                    .join("hypr")
                    .join(sig_str)
                    .join(".socket.sock"),
            );
        }
        candidates.push(
            PathBuf::from("/tmp/hypr")
                .join(sig_str)
                .join(".socket.sock"),
        );
        for candidate in candidates {
            if candidate.exists() && probe_hyprland_virtual_output_ipc_socket(&candidate) {
                return true;
            }
        }
    }

    if let Some(swaysock) = std::env::var_os("SWAYSOCK")
        && !swaysock.is_empty()
    {
        let path = PathBuf::from(swaysock);
        if path.exists() && probe_sway_virtual_output_ipc_socket(&path) {
            return true;
        }
    }

    if let Some(nirisock) = std::env::var_os("NIRI_SOCKET")
        && !nirisock.is_empty()
    {
        let path = PathBuf::from(nirisock);
        if path.exists() && probe_niri_virtual_output_ipc_socket(&path) {
            return true;
        }
    }

    false
}

/// Read-only probe against a Hyprland IPC command socket (`j/monitors`).
pub fn probe_hyprland_virtual_output_ipc_socket(socket_path: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    if stream.write_all(b"j/monitors").is_err() {
        return false;
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut raw = Vec::new();
    let mut limited = stream.take(65_536);
    if limited.read_to_end(&mut raw).is_err() || raw.is_empty() {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(&raw).is_ok_and(|val| val.is_array())
}

/// Read-only probe against a Sway i3-ipc socket (`GET_VERSION`, confirming Sway rather than X11 i3).
pub fn probe_sway_virtual_output_ipc_socket(socket_path: &Path) -> bool {
    const I3_IPC_MAGIC: &[u8; 6] = b"i3-ipc";
    const I3_IPC_MESSAGE_TYPE_GET_VERSION: u32 = 7;

    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));

    let mut req = [0u8; 14];
    req[..6].copy_from_slice(I3_IPC_MAGIC);
    req[6..10].copy_from_slice(&0u32.to_le_bytes());
    req[10..14].copy_from_slice(&I3_IPC_MESSAGE_TYPE_GET_VERSION.to_le_bytes());
    if stream.write_all(&req).is_err() {
        return false;
    }

    let mut hdr = [0u8; 14];
    if stream.read_exact(&mut hdr).is_err() {
        return false;
    }
    if &hdr[..6] != I3_IPC_MAGIC {
        return false;
    }
    let payload_len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
    let msg_type = u32::from_le_bytes([hdr[10], hdr[11], hdr[12], hdr[13]]);
    if msg_type != I3_IPC_MESSAGE_TYPE_GET_VERSION || payload_len == 0 || payload_len > 65_536 {
        return false;
    }
    let mut payload = vec![0u8; payload_len];
    if stream.read_exact(&mut payload).is_err() {
        return false;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&payload) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    let variant_is_sway = obj
        .get("variant")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("sway"));
    let human_mentions_sway = obj
        .get("human_readable")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.to_ascii_lowercase().contains("sway"));
    variant_is_sway || human_mentions_sway
}

/// Read-only probe against a niri IPC socket.
///
/// Current niri (up through 26.04) does not expose dynamic virtual output creation over IPC,
/// so this probe strictly returns `false` without guessing from version strings.
pub fn probe_niri_virtual_output_ipc_socket(_socket_path: &Path) -> bool {
    false
}
