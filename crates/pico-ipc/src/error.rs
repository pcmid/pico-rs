use std::path::PathBuf;

use crate::version::IpcVersion;

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("system I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization or deserialization failed: {0}")]
    Json(#[from] serde_json::Error),

    #[error("XDG_RUNTIME_DIR is unset or not an absolute path")]
    InvalidXdgRuntimeDir,

    #[error("runtime directory security check failed ({path}): {reason}")]
    UnsafeRuntimeDir { path: PathBuf, reason: &'static str },

    #[error("single-instance lock already held: {path}")]
    AlreadyLocked { path: PathBuf },

    #[error("IPC protocol major version mismatch: local {local}, peer {peer}")]
    VersionMismatch { local: IpcVersion, peer: IpcVersion },

    #[error("IPC frame payload length {len} exceeds limit {max}")]
    FrameTooLarge { len: usize, max: usize },

    #[error("SCM_RIGHTS file descriptor count {count} exceeds limit {max}")]
    TooManyFds { count: usize, max: usize },

    #[error("kernel truncated SCM_RIGHTS control message (MSG_CTRUNC)")]
    AncillaryTruncated,

    #[error("IPC connection closed unexpectedly before frame completed")]
    UnexpectedEof,

    #[error("shared memory validation failed: {0}")]
    InvalidShm(&'static str),
}
