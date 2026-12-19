//! Cross-compositor unprivileged desktop input injection (`DesktopInputInjector`).
//!
//! Tiered automatic backend selection without root privileges or compositor-name hardcoding:
//! - **Tier 1**: Native Wayland virtual input (`zwlr_virtual_pointer_manager_v1` +
//!   `zwp_virtual_keyboard_manager_v1`), binding per-output v2 virtual pointers when available
//!   and uploading a full standard US evdev XKB keymap via `memfd_create`.
//! - **Tier 2**: XDG `RemoteDesktop` Portal (`zbus`) + pure Rust `libei`/EIS (`reis::ei`) via
//!   `ConnectToEIS`, automatically falling back to Portal DBus `Notify*` methods when
//!   `ConnectToEIS` is unsupported.
//! - **Tier 3**: Linux `/dev/uinput` virtual HID fallback via direct `libc::ioctl` calls
//!   (zero additional crates), mapping target display normalized coordinates into the
//!   multi-monitor bounding box.
//!
//! All injection work runs on a dedicated non-blocking OS worker thread fed by a bounded
//! channel so `DaemonCore`'s TCP control loop is never blocked. Pressed buttons and keys
//! are tracked and automatically released on stream stop, disconnect, toggle-off, or drop.

mod eis;
mod injector;
mod keymap;
mod portal;
mod portal_dbus;
mod types;
mod uinput;
mod wayland;
mod wayland_state;
mod worker;

const LOG_TARGET: &str = module_path!();

pub use eis::EiInputClient;
pub use injector::DesktopInputInjector;
pub use keymap::standard_us_evdev_xkb_keymap;
pub use portal::PortalRemoteDesktopBackend;
pub use types::{
    DesktopInputBackend, DesktopInputCommand, DesktopInputTier, DisplayTargetGeometry,
    PressedInputState, XKB_MOD_CONTROL, XKB_MOD_LOCK, XKB_MOD_MOD1, XKB_MOD_MOD2, XKB_MOD_MOD4,
    XKB_MOD_SHIFT, XkbModifierState, clamp_norm_coord, map_display_norm_to_bounding_box,
    map_norm_to_u32_extent, normalize_motion_scroll_detents,
};
pub use uinput::{
    SELF_UINPUT_NAME, SELF_UINPUT_PRODUCT, SELF_UINPUT_VENDOR, UI_ABS_SETUP, UI_DEV_CREATE,
    UI_DEV_DESTROY, UI_DEV_SETUP, UI_GET_SYSNAME_64, UI_SET_ABSBIT, UI_SET_EVBIT, UI_SET_KEYBIT,
    UI_SET_PROPBIT, UI_SET_RELBIT, UinputAbsInfo, UinputAbsSetup, UinputDesktopInputBackend,
    UinputInputId, UinputSetup, register_self_uinput_inode, snapshot_self_uinput_inodes,
    unregister_self_uinput_inode,
};
pub use wayland::WaylandVirtualInputBackend;

#[cfg(test)]
use self::portal_dbus::{PortalRemoteStreamTarget, select_portal_remote_stream};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_portal_remote_stream_matches_9digit_display_id_by_index_without_connector_or_origin()
    {
        let displays = vec![
            DisplayTargetGeometry {
                display_id: "100000001".to_owned(),
                connector_name: String::new(),
                origin_x: 100,
                origin_y: 200,
                width: 1920,
                height: 1080,
            },
            DisplayTargetGeometry {
                display_id: "200000002".to_owned(),
                connector_name: String::new(),
                origin_x: 2020,
                origin_y: 200,
                width: 2560,
                height: 1440,
            },
        ];
        // Portal streams omit mapping_id and report unmatched (0, 0) origins.
        let streams = vec![
            PortalRemoteStreamTarget {
                stream_id: 11,
                mapping_id: None,
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            PortalRemoteStreamTarget {
                stream_id: 22,
                mapping_id: None,
                origin_x: 0,
                origin_y: 0,
                width: 2560,
                height: 1440,
            },
        ];

        let primary = select_portal_remote_stream(&streams, &displays, "100000001")
            .expect("must select primary stream by display index");
        assert_eq!(primary.stream_id, 11);

        let secondary = select_portal_remote_stream(&streams, &displays, "200000002")
            .expect("must select secondary stream by 9-digit display_id index fallback");
        assert_eq!(secondary.stream_id, 22);

        // Legacy `pico_phys_` prefix fallback remains intact.
        let legacy = select_portal_remote_stream(&streams, &displays, "pico_phys_1")
            .expect("legacy pico_phys_1 fallback must still resolve index 1");
        assert_eq!(legacy.stream_id, 22);
    }
}
