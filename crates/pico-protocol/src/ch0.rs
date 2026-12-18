use bytes::{BufMut, Bytes, BytesMut};
use prost::Message;

use crate::error::ProtocolError;
use crate::frame::{CHANNEL_CH0, encode_mux_frame_bytes};
use crate::messages::{
    AllocateSwitchChannelEvent, ClockSyncRequest, ClockSyncResponse, ConnectPeerServiceRequest,
    ConnectPeerServiceResponse, EventMessage, KeepAliveMessage, ProcessServiceResponse, RpcResult,
};

pub const CH0_FLAG_REQUEST: u8 = 0x30;
pub const CH0_FLAG_RESPONSE: u8 = 0x40;
pub const CH0_NOTIFY_PREFIX: u16 = 0x2000;
pub const CH0_NOTIFY_MASK: u16 = 0xF000;
pub const CH0_NOTIFY_CMD_MASK: u16 = 0x0FFF;

pub const CMD_CONNECT_PEER_SERVICE: u32 = 101;
pub const CMD_PROCESS_SERVICE_REQUEST: u32 = 201;
pub const CMD_KEEP_ALIVE: u32 = 3001;
pub const CMD_CLOCK_SYNC: u32 = 3002;

pub const SWITCH_NAME_PICO_CONNECT: &str = "PICOConnect";
pub const SWITCH_NAME_PDC: &str = "PDC";
pub const EVENT_NAME_ALLOCATE_SWITCH_CHANNEL: &str = "AllocateSwitchChannelEvent";

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct Ch0RequestWireEnvelope {
    #[prost(uint32, tag = "1")]
    cmd: u32,
    #[prost(uint32, tag = "2")]
    seq: u32,
    #[prost(bytes = "vec", tag = "3")]
    payload: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct Ch0ResponseWireEnvelope {
    #[prost(uint32, tag = "1")]
    seq: u32,
    #[prost(int32, tag = "2")]
    error_code: i32,
    #[prost(bytes = "vec", tag = "3")]
    payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ch0Packet {
    Request {
        cmd: u32,
        seq: u32,
        payload: Bytes,
    },
    Response {
        seq: u32,
        error_code: i32,
        payload: Bytes,
    },
    Notify {
        cmd: u16,
        payload: Bytes,
    },
}

impl Ch0Packet {
    pub fn encode(&self) -> Result<Bytes, ProtocolError> {
        match self {
            Self::Request { cmd, seq, payload } => {
                let env = Ch0RequestWireEnvelope {
                    cmd: *cmd,
                    seq: *seq,
                    payload: payload.to_vec(),
                };
                let mut buf = BytesMut::with_capacity(1 + env.encoded_len());
                buf.put_u8(CH0_FLAG_REQUEST);
                env.encode(&mut buf)?;
                Ok(buf.freeze())
            }
            Self::Response {
                seq,
                error_code,
                payload,
            } => {
                let env = Ch0ResponseWireEnvelope {
                    seq: *seq,
                    error_code: *error_code,
                    payload: payload.to_vec(),
                };
                let mut buf = BytesMut::with_capacity(1 + env.encoded_len());
                buf.put_u8(CH0_FLAG_RESPONSE);
                env.encode(&mut buf)?;
                Ok(buf.freeze())
            }
            Self::Notify { cmd, payload } => {
                if *cmd > CH0_NOTIFY_CMD_MASK {
                    return Err(ProtocolError::InvalidCh0Header(
                        "Notify command ID exceeds 12-bit limit (0x0FFF)",
                    ));
                }
                let header = CH0_NOTIFY_PREFIX | (*cmd & CH0_NOTIFY_CMD_MASK);
                let mut buf = BytesMut::with_capacity(2 + payload.len());
                buf.put_u16(header);
                buf.extend_from_slice(payload);
                Ok(buf.freeze())
            }
        }
    }

    pub fn encode_mux_frame(&self) -> Result<Bytes, ProtocolError> {
        let ch0_bytes = self.encode()?;
        encode_mux_frame_bytes(CHANNEL_CH0, &ch0_bytes)
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ProtocolError> {
        let Some(&first) = raw.first() else {
            return Err(ProtocolError::InvalidCh0Header("empty Ch0 payload"));
        };
        match first {
            CH0_FLAG_REQUEST => {
                let env = Ch0RequestWireEnvelope::decode(&raw[1..])?;
                Ok(Self::Request {
                    cmd: env.cmd,
                    seq: env.seq,
                    payload: Bytes::from(env.payload),
                })
            }
            CH0_FLAG_RESPONSE => {
                let env = Ch0ResponseWireEnvelope::decode(&raw[1..])?;
                Ok(Self::Response {
                    seq: env.seq,
                    error_code: env.error_code,
                    payload: Bytes::from(env.payload),
                })
            }
            b if (b & 0xF0) == 0x20 => {
                if raw.len() < 2 {
                    return Err(ProtocolError::InvalidCh0Header(
                        "Ch0 Notify header shorter than 2 bytes",
                    ));
                }
                let word = u16::from_be_bytes([raw[0], raw[1]]);
                if (word & CH0_NOTIFY_MASK) != CH0_NOTIFY_PREFIX {
                    return Err(ProtocolError::InvalidCh0Header("Ch0 Notify flag mismatch"));
                }
                Ok(Self::Notify {
                    cmd: word & CH0_NOTIFY_CMD_MASK,
                    payload: Bytes::copy_from_slice(&raw[2..]),
                })
            }
            _ => Err(ProtocolError::InvalidCh0Header(
                "unknown Ch0 leading type flag",
            )),
        }
    }

    pub fn request_from_message<M: Message>(cmd: u32, seq: u32, msg: &M) -> Self {
        Self::Request {
            cmd,
            seq,
            payload: Bytes::from(msg.encode_to_vec()),
        }
    }

    pub fn response_from_message<M: Message>(seq: u32, error_code: i32, msg: &M) -> Self {
        Self::Response {
            seq,
            error_code,
            payload: Bytes::from(msg.encode_to_vec()),
        }
    }
}

pub fn build_connect_peer_service_request(seq: u32, req: &ConnectPeerServiceRequest) -> Ch0Packet {
    Ch0Packet::request_from_message(CMD_CONNECT_PEER_SERVICE, seq, req)
}

pub fn build_connect_peer_service_response(
    seq: u32,
    resp: &ConnectPeerServiceResponse,
) -> Ch0Packet {
    Ch0Packet::response_from_message(seq, 0, resp)
}

pub fn build_allocate_switch_channel_request(
    seq: u32,
    service_name: impl Into<String>,
    channel_id: u32,
) -> Ch0Packet {
    let inner = AllocateSwitchChannelEvent {
        service_name: service_name.into(),
        channel_id,
    };
    let event = EventMessage {
        event_type: EVENT_NAME_ALLOCATE_SWITCH_CHANNEL.to_owned(),
        contents: inner.encode_to_vec(),
    };
    Ch0Packet::request_from_message(CMD_PROCESS_SERVICE_REQUEST, seq, &event)
}

pub fn build_allocate_switch_channel_response(seq: u32) -> Ch0Packet {
    let resp = ProcessServiceResponse {
        result: Some(RpcResult::success()),
    };
    Ch0Packet::response_from_message(seq, 0, &resp)
}

pub fn decode_allocate_switch_channel(
    payload: &[u8],
) -> Result<AllocateSwitchChannelEvent, ProtocolError> {
    let event = EventMessage::decode(payload)?;
    if event.event_type != EVENT_NAME_ALLOCATE_SWITCH_CHANNEL {
        return Err(ProtocolError::InvalidCh0Header(
            "Ch0 cmd=201 inner event name is not AllocateSwitchChannelEvent",
        ));
    }
    Ok(AllocateSwitchChannelEvent::decode(
        event.contents.as_slice(),
    )?)
}

pub fn build_keep_alive_request(seq: u32, msg: &KeepAliveMessage) -> Ch0Packet {
    Ch0Packet::request_from_message(CMD_KEEP_ALIVE, seq, msg)
}

pub fn build_keep_alive_response(seq: u32, msg: &KeepAliveMessage) -> Ch0Packet {
    Ch0Packet::response_from_message(seq, 0, msg)
}

pub fn build_clock_sync_request(seq: u32, req: &ClockSyncRequest) -> Ch0Packet {
    Ch0Packet::request_from_message(CMD_CLOCK_SYNC, seq, req)
}

pub fn build_clock_sync_response(seq: u32, resp: &ClockSyncResponse) -> Ch0Packet {
    Ch0Packet::response_from_message(seq, 0, resp)
}

/// 四时间戳 NTP 时钟偏移纯计算函数（纳秒），直接以 `* 500` 保留奇微秒半步精度。
pub fn compute_ntp_offset_ns(t1_us: u64, t2_us: u64, t3_us: u64, t4_us: u64) -> i64 {
    let sum = (i128::from(t2_us) - i128::from(t1_us)) + (i128::from(t3_us) - i128::from(t4_us));
    let ns = sum.saturating_mul(500);
    ns.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}
