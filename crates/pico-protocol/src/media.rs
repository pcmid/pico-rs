//! 阶段 2 媒体帧、60 字节混合端序视频包头、2 字节 `0xbd 0x01` IDR 反馈、
//! `"PUPB"` 单播 UDP 探针、HEVC 64 像素对齐与码率/配置纯函数。
//!
//! 全部函数严格无状态、零系统时钟调用、零网络/文件 I/O，依据 `docs/STAGE2_PROTOCOL_SPEC.md` 实现。

use bytes::{BufMut, Bytes, BytesMut};
use serde_json::{Value, json};

use crate::config::{
    StreamingSettings, build_base_audio_wire_map, build_base_desktop_wire_map,
    build_base_game_wire_map, clamp_audio_mic_volume_pct,
};
use crate::error::ProtocolError;
use crate::frame::encode_mux_frame_bytes;

/// 桌面与 VR 视频通道共用的固定 60 字节前置二进制包头长度。
pub const VIDEO_FRAME_HEADER_LEN: usize = 60;

/// Annex-B 4 字节起始码 `00 00 00 01`。
pub const ANNEX_B_START_CODE_4: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// 头显在视频轨逆向通道发送的 2 字节按需 IDR 关键帧请求载荷。
pub const IDR_REQUEST_PAYLOAD: [u8; 2] = [0xBD, 0x01];

/// 双向 48 kHz / 2 ch / s16le / 10 ms 裸 PCM 音频帧固定长度（0 字节内层头）。
pub const AUDIO_PCM_FRAME_BYTES: usize = 1_920;

/// `"PUPB"` 单播 UDP 链路探针魔数。
pub const PUPB_MAGIC: [u8; 4] = *b"PUPB";
pub const PUPB_VERSION: u8 = 0x01;
pub const PUPB_MSG_REQUEST: u8 = 0x01;
pub const PUPB_MSG_RESPONSE: u8 = 0x02;
pub const PUPB_FLAG_SMALL: u16 = 0x0000;
pub const PUPB_FLAG_MTU_PROBE: u16 = 0x0100;
pub const PUPB_REQUEST_SMALL_LEN: usize = 64;
pub const PUPB_REQUEST_MTU_LEN: usize = 1_200;
pub const PUPB_RESPONSE_LEN: usize = 40;

/// 将桌面可见宽度或高度向上对齐至 HEVC 64 像素整数倍（与官方 PC 端宽/高成对 `AlignValue(dim, 64)` 对齐）。
pub const fn align_hevc_dim_64(dim: u32) -> u32 {
    if dim == 0 {
        return 64;
    }
    dim.div_ceil(64) * 64
}

/// 将桌面可见高度向上对齐至 HEVC 64 像素整数倍（与 `S09` `2160 -> 2176`、`1440 -> 1472` 一致）。
pub const fn align_hevc_height_64(height: u32) -> u32 {
    align_hevc_dim_64(height)
}

/// 头显桌面串流请求码率精确整数换算公式（`S09` 5 次协商 100% 吻合）：
/// `floor(81920 * width * height * frame_rate / (3840 * 2160 * 60))`。
pub fn compute_desktop_bitrate_kbps(width: u32, height: u32, frame_rate: u32) -> u32 {
    const BASE_PIXELS_PER_SEC: u128 = 3840u128 * 2160u128 * 60u128;
    const BASE_BITRATE_KBPS: u128 = 81_920u128;
    let num = BASE_BITRATE_KBPS
        .saturating_mul(u128::from(width))
        .saturating_mul(u128::from(height))
        .saturating_mul(u128::from(frame_rate));
    let kbps = num / BASE_PIXELS_PER_SEC;
    kbps.min(u128::from(u32::MAX)) as u32
}

/// `autoRatePanel.qosRatio` 精确换算公式（`S09` 82/82 样本小数点后 15 位吻合）。
pub fn compute_auto_rate_panel_qos_ratio(final_rx_kbps: u32, game_bitrate_mbps: u32) -> f64 {
    let denom_kbps = game_bitrate_mbps.max(1).saturating_mul(1_000);
    compute_auto_rate_panel_qos_ratio_for_kbps(final_rx_kbps, denom_kbps)
}

/// 按 kbps 分母计算 `autoRatePanel.qosRatio`（兼容桌面串流非整 Mbps 目标上限与 VR `game.bitrateMbps * 1000`）。
pub fn compute_auto_rate_panel_qos_ratio_for_kbps(
    final_rx_kbps: u32,
    ceiling_bitrate_kbps: u32,
) -> f64 {
    let denom = f64::from(ceiling_bitrate_kbps.max(1));
    f64::from(final_rx_kbps) / denom
}

/// 编码 `ControlTrack`（`0x20 0xC9` + `ChangeConfigEvent`）使用的 1 Hz `autoRatePanel` JSON。
pub fn encode_auto_rate_panel_json(active: bool, qos_ratio: f64, target_kbps: u32) -> String {
    let ratio = if qos_ratio.is_finite() && qos_ratio >= 0.0 {
        qos_ratio
    } else {
        0.0
    };
    json!({
        "autoRatePanel": {
            "active": active,
            "qosRatio": ratio,
            "targetKbps": target_kbps
        }
    })
    .to_string()
}

/// 编码桌面 `SetStreamingSessionParamRequest.field_203` 桌面参数 JSON。
pub fn encode_desktop_session_config_json(
    settings: &StreamingSettings,
) -> Result<String, ProtocolError> {
    let mut map = build_base_desktop_wire_map(settings, false)?;
    map.insert("privacyMode".to_owned(), Value::Bool(false));
    Ok(serde_json::to_string(&Value::Object(map))?)
}

/// 编码 `SetStreamingSessionParamRequest.field_204` 音频参数 JSON（桌面与 VR 共用）。
pub fn encode_audio_session_config_json(
    settings: &StreamingSettings,
) -> Result<String, ProtocolError> {
    let mut map = build_base_audio_wire_map(settings);
    map.insert("changeDefaultMic".to_owned(), Value::Bool(true));
    map.insert("micDenoise".to_owned(), Value::Bool(true));
    map.insert(
        "micVolume".to_owned(),
        Value::from(clamp_audio_mic_volume_pct(settings.audio_mic_volume_pct)),
    );
    Ok(serde_json::to_string(&Value::Object(map))?)
}

/// 编码 VR `SetStreamingSessionParamRequest.field_203` 游戏配置 JSON（显式指定协商后位深 `8` / `10`）。
pub fn encode_vr_game_session_config_json_with_bit_depth(
    settings: &StreamingSettings,
    eye_width: u32,
    eye_height: u32,
    bitrate_mbps: u32,
    refresh_rate: f64,
    codec_name: &str,
    bit_depth: u8,
) -> Result<String, ProtocolError> {
    settings.validate()?;
    let mut map = build_base_game_wire_map(settings, false, false, false)?;
    map.insert("bitDepth".to_owned(), Value::from(bit_depth));
    map.insert("bitrateMbps".to_owned(), Value::from(bitrate_mbps.max(1)));
    map.insert("bright".to_owned(), Value::from(1));
    map.insert("codec".to_owned(), Value::String(codec_name.to_owned()));
    map.insert("contrast".to_owned(), Value::from(1));
    map.insert(
        "controllerOffset".to_owned(),
        json!({
            "left":  {"pitch": 33, "roll": 0, "x": -0.002, "y": 0.007, "yaw": -3, "z": -0.075},
            "right": {"pitch": 33, "roll": 0, "x":  0.002, "y": 0.007, "yaw":  3, "z": -0.075},
        }),
    );
    map.insert("dpMode".to_owned(), Value::from(0));
    map.insert(
        "frameBuffer".to_owned(),
        Value::Bool(settings.game_frame_buffer),
    );
    map.insert("hmdSensitivity".to_owned(), Value::from(33));
    map.insert("refreshRate".to_owned(), Value::from(refresh_rate));
    map.insert(
        "resolution".to_owned(),
        json!({ "height": eye_height, "width": eye_width }),
    );
    map.insert("saturation".to_owned(), Value::from(1.2));
    Ok(serde_json::to_string(&Value::Object(map))?)
}

/// 官方 ET-AADT 屏幕归一化坐标安全区间 `[7/24, 17/24]`（经 `u = 1.5 * s - 0.25` 精确映射到 `[0.1875, 0.8125]`）。
pub const FOVEATION_SCREEN_S_MIN: f32 = 7.0 / 24.0;
pub const FOVEATION_SCREEN_S_MAX: f32 = 17.0 / 24.0;
pub const FOVEATION_UV_MIN: f32 = 0.1875;
pub const FOVEATION_UV_MAX: f32 = 0.8125;

/// 按单眼逻辑渲染尺寸（像素）将 ET-AADT 第一级 `u` 空间注视中心对齐到 4:2:0 色度偶数编码像素网格：
/// - 普通档（`render_dim < 3000`）：步长 `step_s = 5.0 / render_dim`，按 `render_dim % 20` 补偿偶数网格相位，
///   使 `render_dim = 1920` 等价于 `1/256` 步长且各档位中心 `0.5` 精确落回偶数网格；
/// - 高分档（`render_dim >= 3000`）：步长 `step_s = 25.0 / render_dim`（`5184` 档带 `2/25` 相位补偿）。
pub fn snap_foveation_uv_for_render_dim(u_raw: f32, render_dim: u32) -> f32 {
    if !u_raw.is_finite() {
        return 0.5;
    }
    let s_min = 7.0_f64 / 24.0_f64;
    let s_max = 17.0_f64 / 24.0_f64;
    let s = ((f64::from(u_raw) + 0.25) / 1.5).clamp(s_min, s_max);
    let dim = render_dim.max(1);
    let large_tier = dim >= 3000;
    let (step_num, phase_px) = if large_tier {
        let phase = if dim == 5184 { 2.0_f64 } else { 0.0_f64 };
        (25.0_f64, phase)
    } else {
        let phase = match dim % 20 {
            12 => 1.0_f64,
            4 => 2.0_f64,
            16 => 3.0_f64,
            8 => 4.0_f64,
            _ => 0.0_f64,
        };
        (5.0_f64, phase)
    };
    let step_s = step_num / f64::from(dim);
    let phase_frac = phase_px / step_num;
    let idx = ((s / step_s) - phase_frac).round();
    let mut s_snapped = (idx + phase_frac) * step_s;
    const BOUND_EPS: f64 = 1e-12;
    while s_snapped < s_min - BOUND_EPS {
        s_snapped += step_s;
    }
    while s_snapped > s_max + BOUND_EPS {
        s_snapped -= step_s;
    }
    ((1.5 * s_snapped - 0.25) as f32).clamp(FOVEATION_UV_MIN, FOVEATION_UV_MAX)
}

/// 将 AADT 归一化注视点坐标钳制到 `[0.0, 1.0]` 并按 `SD (1920)` 对应的 `1/256` (`0.00390625`) 步长量化。
pub fn quantize_foveation_coord(v: f32) -> f32 {
    if !v.is_finite() {
        return 0.5;
    }
    (v.clamp(0.0, 1.0) * 256.0).round() / 256.0
}

/// 将四元数 `(qx, qy, qz, qw)` 整体取反为 `-q`（仅作四元数符号等价辅助函数；
/// 官方双端 60B 视频包头原样写入渲染位姿 `+q`，不再做取反）。
pub const fn negate_quat_xyzw(q: [f32; 4]) -> [f32; 4] {
    [-q[0], -q[1], -q[2], -q[3]]
}

/// 60 字节（`0x3C`）混合端序视频帧前置包头（桌面 HEVC 与 VR 双目 H.264/HEVC 共用）。
///
/// 端序规则（`S09` + `S10` + 双端官方二进制核实）：
/// - `[0..4]`、`[40..60]` 整型字段均为 **大端序（Big-Endian）**；
/// - `[4..40]` 9 个 IEEE-754 `float32`（四元数 + 位置 + 逐眼注视点）均为 **小端序（Little-Endian）**。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoFrameHeader {
    /// `[0..4]` u32 BE：帧序号（起流/重建从 0 递增；按需 IDR 不归零）。
    pub frame_index: u32,
    /// `[4..20]` 4 × f32 LE：VR 渲染四元数 `(qx, qy, qz, qw)`（原样正号 `+q`；桌面恒为全 0）。
    pub pose_quat_xyzw: [f32; 4],
    /// `[20..32]` 3 × f32 LE：VR 渲染头显位置 `(px, py, pz)`（米；桌面恒为全 0）。
    pub pose_pos_xyz: [f32; 3],
    /// `[32..40]` 2 × f32 LE：逐眼独立 ET-AADT 第一级 `u` 空间注视中心 `(g_u, g_v)`（桌面恒为全 0）。
    pub foveation_uv: [f32; 2],
    /// `[40..48]` u64 BE：桌面填 PC 单调时钟纳秒；VR 原样回显本帧渲染锁定位姿对应的头显 `CLOCK_MONOTONIC` 纳秒。
    pub timestamp_ns: u64,
    /// `[48..52]` u32 BE：桌面填发包 PC 毫秒时钟；VR 填位姿年龄/传输延迟毫秒数。
    pub send_ts_or_pose_age_ms: u32,
    /// `[52..56]` u32 BE：单帧编码耗时（毫秒）。
    pub encode_duration_ms: u32,
    /// `[56..60]` u32 BE：桌面与 VR 首帧填 0；VR 活跃期填 PC 渲染耗时（毫秒，`render_latency_ms`）。
    pub render_duration_ms: u32,
}

impl VideoFrameHeader {
    /// 构造桌面模式 60 字节包头（`[4..40]` 与 `[56..60]` 严格置零）。
    pub const fn desktop(
        frame_index: u32,
        capture_timestamp_ns: u64,
        send_timestamp_ms: u32,
        encode_duration_ms: u32,
    ) -> Self {
        Self {
            frame_index,
            pose_quat_xyzw: [0.0; 4],
            pose_pos_xyz: [0.0; 3],
            foveation_uv: [0.0; 2],
            timestamp_ns: capture_timestamp_ns,
            send_ts_or_pose_age_ms: send_timestamp_ms,
            encode_duration_ms,
            render_duration_ms: 0,
        }
    }

    /// 构造 VR 模式 60 字节包头：按双端官方二进制契约原样写入渲染四元数 `render_quat_xyzw`
    /// 以及调用方已按当前渲染分辨率色度网格对齐的逐眼注视点 `foveation_uv`（仅做有限性与 `[0, 1]` 护栏，不再硬编码 `1/256` 二次破坏）。
    #[allow(clippy::too_many_arguments)]
    pub fn vr_from_hmd_pose(
        frame_index: u32,
        render_quat_xyzw: [f32; 4],
        render_pos_xyz: [f32; 3],
        foveation_uv: [f32; 2],
        hmd_pose_timestamp_ns: u64,
        pose_age_ms: u32,
        encode_duration_ms: u32,
        render_duration_ms: u32,
    ) -> Self {
        let sanitize_uv = |v: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.5 };
        Self {
            frame_index,
            pose_quat_xyzw: render_quat_xyzw,
            pose_pos_xyz: render_pos_xyz,
            foveation_uv: [sanitize_uv(foveation_uv[0]), sanitize_uv(foveation_uv[1])],
            timestamp_ns: hmd_pose_timestamp_ns,
            send_ts_or_pose_age_ms: pose_age_ms,
            encode_duration_ms,
            render_duration_ms,
        }
    }

    pub fn encode(&self) -> [u8; VIDEO_FRAME_HEADER_LEN] {
        let mut out = [0u8; VIDEO_FRAME_HEADER_LEN];
        out[0..4].copy_from_slice(&self.frame_index.to_be_bytes());
        out[4..8].copy_from_slice(&self.pose_quat_xyzw[0].to_le_bytes());
        out[8..12].copy_from_slice(&self.pose_quat_xyzw[1].to_le_bytes());
        out[12..16].copy_from_slice(&self.pose_quat_xyzw[2].to_le_bytes());
        out[16..20].copy_from_slice(&self.pose_quat_xyzw[3].to_le_bytes());
        out[20..24].copy_from_slice(&self.pose_pos_xyz[0].to_le_bytes());
        out[24..28].copy_from_slice(&self.pose_pos_xyz[1].to_le_bytes());
        out[28..32].copy_from_slice(&self.pose_pos_xyz[2].to_le_bytes());
        out[32..36].copy_from_slice(&self.foveation_uv[0].to_le_bytes());
        out[36..40].copy_from_slice(&self.foveation_uv[1].to_le_bytes());
        out[40..48].copy_from_slice(&self.timestamp_ns.to_be_bytes());
        out[48..52].copy_from_slice(&self.send_ts_or_pose_age_ms.to_be_bytes());
        out[52..56].copy_from_slice(&self.encode_duration_ms.to_be_bytes());
        out[56..60].copy_from_slice(&self.render_duration_ms.to_be_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ProtocolError> {
        if raw.len() < VIDEO_FRAME_HEADER_LEN {
            return Err(ProtocolError::InvalidVideoHeader(
                "video frame payload shorter than 60 bytes",
            ));
        }
        let read_u32_be =
            |off: usize| u32::from_be_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
        let read_f32_le =
            |off: usize| f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
        let timestamp_ns = u64::from_be_bytes([
            raw[40], raw[41], raw[42], raw[43], raw[44], raw[45], raw[46], raw[47],
        ]);
        Ok(Self {
            frame_index: read_u32_be(0),
            pose_quat_xyzw: [
                read_f32_le(4),
                read_f32_le(8),
                read_f32_le(12),
                read_f32_le(16),
            ],
            pose_pos_xyz: [read_f32_le(20), read_f32_le(24), read_f32_le(28)],
            foveation_uv: [read_f32_le(32), read_f32_le(36)],
            timestamp_ns,
            send_ts_or_pose_age_ms: read_u32_be(48),
            encode_duration_ms: read_u32_be(52),
            render_duration_ms: read_u32_be(56),
        })
    }
}

/// 严格按固定 60 字节切分视频包头与 Annex-B 码流载荷（绝不在包头内搜索 `00 00 00 01`）。
pub fn split_video_frame_payload(
    payload: &[u8],
) -> Result<(VideoFrameHeader, &[u8]), ProtocolError> {
    if payload.len() < VIDEO_FRAME_HEADER_LEN {
        return Err(ProtocolError::InvalidVideoHeader(
            "video frame payload shorter than 60 bytes",
        ));
    }
    let header = VideoFrameHeader::decode(&payload[..VIDEO_FRAME_HEADER_LEN])?;
    Ok((header, &payload[VIDEO_FRAME_HEADER_LEN..]))
}

pub fn encode_video_frame_payload(header: &VideoFrameHeader, bitstream: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(VIDEO_FRAME_HEADER_LEN + bitstream.len());
    buf.put_slice(&header.encode());
    buf.put_slice(bitstream);
    buf.freeze()
}

pub fn encode_video_mux_frame(
    channel: u8,
    header: &VideoFrameHeader,
    bitstream: &[u8],
) -> Result<Bytes, ProtocolError> {
    let payload = encode_video_frame_payload(header, bitstream);
    encode_mux_frame_bytes(channel, &payload)
}

/// 判断视频轨逆向通道收到的载荷是否为 2 字节按需 IDR 请求 `0xbd 0x01`。
pub fn is_idr_request_payload(payload: &[u8]) -> bool {
    payload == IDR_REQUEST_PAYLOAD
}

/// 编码 7 字节按需 IDR 请求 Switch 帧：`[channel][00 00 00 02][bd 01]`。
pub fn encode_idr_request_mux_frame(channel: u8) -> Result<Bytes, ProtocolError> {
    encode_mux_frame_bytes(channel, &IDR_REQUEST_PAYLOAD)
}

// =============================================================================
// `"PUPB"` 单播 UDP 链路探针（64 B / 1,200 B 请求 <-> 40 B 响应，全大端）
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpProbeRequest {
    pub probe_session_id: u64,
    pub seq: u32,
    pub pc_send_ts_ms: u64,
    /// `false` = 64 B 标准探针（`flags = 0x0000`）；`true` = 1,200 B VR MTU 探针（`flags = 0x0100`）。
    pub mtu_probe: bool,
}

impl UdpProbeRequest {
    pub fn encode(&self) -> Vec<u8> {
        let len = if self.mtu_probe {
            PUPB_REQUEST_MTU_LEN
        } else {
            PUPB_REQUEST_SMALL_LEN
        };
        let flags = if self.mtu_probe {
            PUPB_FLAG_MTU_PROBE
        } else {
            PUPB_FLAG_SMALL
        };
        let mut out = vec![0u8; len];
        out[0..4].copy_from_slice(&PUPB_MAGIC);
        out[4] = PUPB_VERSION;
        out[5] = PUPB_MSG_REQUEST;
        out[6..8].copy_from_slice(&flags.to_be_bytes());
        out[8..16].copy_from_slice(&self.probe_session_id.to_be_bytes());
        out[16..20].copy_from_slice(&self.seq.to_be_bytes());
        out[20..28].copy_from_slice(&self.pc_send_ts_ms.to_be_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ProtocolError> {
        if raw.len() != PUPB_REQUEST_SMALL_LEN && raw.len() != PUPB_REQUEST_MTU_LEN {
            return Err(ProtocolError::InvalidUdpProbe(
                "PUPB request length must be 64 or 1200 bytes",
            ));
        }
        if raw[0..4] != PUPB_MAGIC {
            return Err(ProtocolError::InvalidUdpProbe("PUPB magic mismatch"));
        }
        if raw[4] != PUPB_VERSION {
            return Err(ProtocolError::InvalidUdpProbe("PUPB version is not 0x01"));
        }
        if raw[5] != PUPB_MSG_REQUEST {
            return Err(ProtocolError::InvalidUdpProbe(
                "PUPB type is not 0x01 request",
            ));
        }
        let flags = u16::from_be_bytes([raw[6], raw[7]]);
        let mtu_probe = match (raw.len(), flags) {
            (PUPB_REQUEST_SMALL_LEN, PUPB_FLAG_SMALL) => false,
            (PUPB_REQUEST_MTU_LEN, PUPB_FLAG_MTU_PROBE) => true,
            _ => {
                return Err(ProtocolError::InvalidUdpProbe(
                    "PUPB request length does not match flags",
                ));
            }
        };
        let probe_session_id = u64::from_be_bytes([
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]);
        let seq = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
        let pc_send_ts_ms = u64::from_be_bytes([
            raw[20], raw[21], raw[22], raw[23], raw[24], raw[25], raw[26], raw[27],
        ]);
        Ok(Self {
            probe_session_id,
            seq,
            pc_send_ts_ms,
            mtu_probe,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpProbeResponse {
    pub probe_session_id: u64,
    pub echo_seq: u32,
    pub echo_pc_send_ts_ms: u64,
    pub rx_cumulative_bytes: u64,
    pub rx_cumulative_pkts: u32,
}

impl UdpProbeResponse {
    pub fn encode(&self) -> [u8; PUPB_RESPONSE_LEN] {
        let mut out = [0u8; PUPB_RESPONSE_LEN];
        out[0..4].copy_from_slice(&PUPB_MAGIC);
        out[4] = PUPB_VERSION;
        out[5] = PUPB_MSG_RESPONSE;
        out[6..8].copy_from_slice(&PUPB_FLAG_SMALL.to_be_bytes());
        out[8..16].copy_from_slice(&self.probe_session_id.to_be_bytes());
        out[16..20].copy_from_slice(&self.echo_seq.to_be_bytes());
        out[20..28].copy_from_slice(&self.echo_pc_send_ts_ms.to_be_bytes());
        out[28..36].copy_from_slice(&self.rx_cumulative_bytes.to_be_bytes());
        out[36..40].copy_from_slice(&self.rx_cumulative_pkts.to_be_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ProtocolError> {
        if raw.len() != PUPB_RESPONSE_LEN {
            return Err(ProtocolError::InvalidUdpProbe(
                "PUPB response length must be 40 bytes",
            ));
        }
        if raw[0..4] != PUPB_MAGIC {
            return Err(ProtocolError::InvalidUdpProbe("PUPB magic mismatch"));
        }
        if raw[4] != PUPB_VERSION {
            return Err(ProtocolError::InvalidUdpProbe("PUPB version is not 0x01"));
        }
        if raw[5] != PUPB_MSG_RESPONSE {
            return Err(ProtocolError::InvalidUdpProbe(
                "PUPB type is not 0x02 response",
            ));
        }
        let probe_session_id = u64::from_be_bytes([
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]);
        let echo_seq = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
        let echo_pc_send_ts_ms = u64::from_be_bytes([
            raw[20], raw[21], raw[22], raw[23], raw[24], raw[25], raw[26], raw[27],
        ]);
        let rx_cumulative_bytes = u64::from_be_bytes([
            raw[28], raw[29], raw[30], raw[31], raw[32], raw[33], raw[34], raw[35],
        ]);
        let rx_cumulative_pkts = u32::from_be_bytes([raw[36], raw[37], raw[38], raw[39]]);
        Ok(Self {
            probe_session_id,
            echo_seq,
            echo_pc_send_ts_ms,
            rx_cumulative_bytes,
            rx_cumulative_pkts,
        })
    }
}

/// 按 `S09` / `S10` 实测规则计算下行 UDP 探针丢包率 `1 - Δrx_pkts / Δseq`，钳制至 `[0.0, 1.0]`。
pub fn compute_udp_probe_loss_ratio(delta_seq: u32, delta_rx_pkts: u32) -> f32 {
    if delta_seq == 0 {
        return 0.0;
    }
    let received = delta_rx_pkts.min(delta_seq);
    (1.0 - (f64::from(received) / f64::from(delta_seq))).clamp(0.0, 1.0) as f32
}
