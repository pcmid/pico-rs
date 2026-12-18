use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::IpcError;

pub const IPC_PROTOCOL_MAJOR: u16 = 2;
pub const IPC_PROTOCOL_MINOR: u16 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct IpcVersion {
    pub major: u16,
    pub minor: u16,
}

impl IpcVersion {
    pub const CURRENT: Self = Self {
        major: IPC_PROTOCOL_MAJOR,
        minor: IPC_PROTOCOL_MINOR,
    };

    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }
}

impl fmt::Display for IpcVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}", self.major, self.minor)
    }
}

pub fn negotiate_version(peer: IpcVersion) -> Result<IpcVersion, IpcError> {
    if peer.major != IPC_PROTOCOL_MAJOR {
        return Err(IpcError::VersionMismatch {
            local: IpcVersion::CURRENT,
            peer,
        });
    }
    #[allow(clippy::unnecessary_min_or_max)]
    let negotiated_minor = peer.minor.min(IPC_PROTOCOL_MINOR);
    Ok(IpcVersion {
        major: IPC_PROTOCOL_MAJOR,
        minor: negotiated_minor,
    })
}
