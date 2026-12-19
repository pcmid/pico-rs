mod auth_dispatch;
mod authorized_session;
mod link_telemetry;
mod slot;
mod virtual_display;

const LOG_TARGET: &str = module_path!();

pub use self::auth_dispatch::{AuthCh1DispatchResult, dispatch_authorized_ch1_event};
pub use self::authorized_session::AuthorizedSession;
pub use self::link_telemetry::{HmdLinkTelemetry, parse_hmd_link_telemetry};
pub use self::slot::{
    ConnId, ConnectionSlot, DisconnectWireAction, PendingConfirmCtx, PendingConfirmTimer,
    VerifiedPermission, build_accept_connect_envelopes,
};
pub use self::virtual_display::{
    MAX_VIRTUAL_DISPLAYS, PhysicalStreamResize, VirtualDisplayCleanup, VirtualDisplayMeta,
    VirtualDisplayRecord,
};
