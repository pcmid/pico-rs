#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("mux frame payload length {len} exceeds limit {max}")]
    FrameTooLarge { len: usize, max: usize },

    #[error("invalid PRC1 preamble frame: channel=0x{channel:02X}, len={len}")]
    InvalidPrc1Header { channel: u8, len: usize },

    #[error("invalid manual IP probe packet: {0}")]
    InvalidManualProbe(&'static str),

    #[error("invalid LAN discovery packet: {0}")]
    InvalidDiscoveryPacket(&'static str),

    #[error("invalid Ch0 control header: {0}")]
    InvalidCh0Header(&'static str),

    #[error("protobuf decode failed: {0}")]
    ProtobufDecode(#[from] prost::DecodeError),

    #[error("protobuf encode failed: {0}")]
    ProtobufEncode(#[from] prost::EncodeError),

    #[error("JSON encode/decode failed: {0}")]
    Json(#[from] serde_json::Error),

    #[error("clipboard payload length {len} must be less than {max} bytes")]
    ClipboardTooLarge { len: usize, max: usize },

    #[error("invalid clipboard payload: {0}")]
    InvalidClipboardPayload(&'static str),

    #[error("invalid config field {field}: {detail}")]
    InvalidConfigValue { field: &'static str, detail: String },

    #[error("unknown Ch1 event name: {event_name}")]
    UnknownCh1Event { event_name: String },

    #[error("invalid 60-byte video header: {0}")]
    InvalidVideoHeader(&'static str),

    #[error("invalid PUPB UDP probe packet: {0}")]
    InvalidUdpProbe(&'static str),

    #[error("invalid 0x20C9 session control/tracking frame: {0}")]
    InvalidSessionControlFrame(&'static str),
}
