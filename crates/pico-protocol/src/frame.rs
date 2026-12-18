use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::error::ProtocolError;

pub const FRAME_HEADER_LEN: usize = 5;
pub const MAX_FRAME_PAYLOAD_LEN: usize = 32 * 1024 * 1024;

pub const CHANNEL_CH0: u8 = 0x00;
pub const CHANNEL_DEFAULT_PICO_CONNECT: u8 = 0x01;
pub const CHANNEL_PREAMBLE: u8 = 0xFE;

pub const PRC1_MAGIC: [u8; 4] = *b"PRC1";
pub const PRC1_PAYLOAD_LEN: usize = 12;
pub const PRC1_FRAME_LEN: usize = FRAME_HEADER_LEN + PRC1_PAYLOAD_LEN;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MuxFrame {
    pub channel: u8,
    pub payload: Bytes,
}

pub fn encode_mux_frame(
    channel: u8,
    payload: &[u8],
    dst: &mut BytesMut,
) -> Result<(), ProtocolError> {
    if payload.len() > MAX_FRAME_PAYLOAD_LEN {
        return Err(ProtocolError::FrameTooLarge {
            len: payload.len(),
            max: MAX_FRAME_PAYLOAD_LEN,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtocolError::FrameTooLarge {
        len: payload.len(),
        max: MAX_FRAME_PAYLOAD_LEN,
    })?;
    dst.reserve(FRAME_HEADER_LEN + payload.len());
    dst.put_u8(channel);
    dst.put_u32(len_u32);
    dst.extend_from_slice(payload);
    Ok(())
}

pub fn encode_mux_frame_bytes(channel: u8, payload: &[u8]) -> Result<Bytes, ProtocolError> {
    let mut buf = BytesMut::with_capacity(FRAME_HEADER_LEN + payload.len());
    encode_mux_frame(channel, payload, &mut buf)?;
    Ok(buf.freeze())
}

pub fn try_decode_mux_frame(src: &mut BytesMut) -> Result<Option<MuxFrame>, ProtocolError> {
    if src.len() < FRAME_HEADER_LEN {
        return Ok(None);
    }
    let channel = src[0];
    let payload_len = u32::from_be_bytes([src[1], src[2], src[3], src[4]]) as usize;
    if payload_len > MAX_FRAME_PAYLOAD_LEN {
        return Err(ProtocolError::FrameTooLarge {
            len: payload_len,
            max: MAX_FRAME_PAYLOAD_LEN,
        });
    }
    if src.len() < FRAME_HEADER_LEN + payload_len {
        return Ok(None);
    }
    src.advance(FRAME_HEADER_LEN);
    let payload = src.split_to(payload_len).freeze();
    Ok(Some(MuxFrame { channel, payload }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prc1Preamble {
    pub token: [u8; 8],
}

impl Prc1Preamble {
    pub const fn new(token: [u8; 8]) -> Self {
        Self { token }
    }

    pub fn encode_frame(&self) -> [u8; PRC1_FRAME_LEN] {
        let mut out = [0u8; PRC1_FRAME_LEN];
        out[0] = CHANNEL_PREAMBLE;
        out[1..5].copy_from_slice(&(PRC1_PAYLOAD_LEN as u32).to_be_bytes());
        out[5..9].copy_from_slice(&PRC1_MAGIC);
        out[9..17].copy_from_slice(&self.token);
        out
    }

    pub fn decode_from_mux(frame: &MuxFrame) -> Result<Self, ProtocolError> {
        if frame.channel != CHANNEL_PREAMBLE || frame.payload.len() != PRC1_PAYLOAD_LEN {
            return Err(ProtocolError::InvalidPrc1Header {
                channel: frame.channel,
                len: frame.payload.len(),
            });
        }
        if frame.payload[0..4] != PRC1_MAGIC {
            return Err(ProtocolError::InvalidPrc1Header {
                channel: frame.channel,
                len: frame.payload.len(),
            });
        }
        let mut token = [0u8; 8];
        token.copy_from_slice(&frame.payload[4..12]);
        Ok(Self { token })
    }
}
