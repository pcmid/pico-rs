use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;

use super::{round_decimals, validate_f64_range, validate_rgb_unit};

pub const COLOR_MODE_NONE_LINKED_UI_GAMMA: f64 = 1.11;
pub const MIN_VR_BITRATE_MBPS: u16 = 20;
pub const MAX_VR_BITRATE_STANDARD_MBPS: u16 = 600;
pub const MAX_VR_BITRATE_AVC_HIGH_MBPS: u16 = 1000;
pub const DEFAULT_AUDIO_MIC_VOLUME_PCT: u8 = 50;
pub const MAX_AUDIO_MIC_VOLUME_PCT: u8 = 100;

pub const fn clamp_audio_mic_volume_pct(raw_pct: u8) -> u8 {
    if raw_pct > MAX_AUDIO_MIC_VOLUME_PCT {
        MAX_AUDIO_MIC_VOLUME_PCT
    } else {
        raw_pct
    }
}

pub fn validate_audio_mic_volume_pct(pct: u8) -> Result<u8, ProtocolError> {
    if pct > MAX_AUDIO_MIC_VOLUME_PCT {
        return Err(ProtocolError::InvalidConfigValue {
            field: "audio.micVolume",
            detail: format!("microphone volume {pct} out of range 0..={MAX_AUDIO_MIC_VOLUME_PCT}"),
        });
    }
    Ok(pct)
}

const fn default_bitrate_smooth() -> u16 {
    20
}

const fn default_bitrate_sd() -> u16 {
    60
}

const fn default_bitrate_hd() -> u16 {
    100
}

const fn default_bitrate_uhd_and_above() -> u16 {
    150
}

/// 原生 Windows PICO Connect v20.6.7.8 游戏显示 8 档清晰度预设（单眼分辨率宽高一致）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VrResolutionPreset {
    #[serde(rename = "smooth")]
    Smooth,
    #[default]
    #[serde(rename = "sd")]
    Sd,
    #[serde(rename = "hd")]
    Hd,
    #[serde(rename = "uhd")]
    Uhd,
    #[serde(rename = "ultra")]
    Ultra,
    #[serde(rename = "ultra_plus", alias = "uhdplus")]
    UltraPlus,
    #[serde(rename = "legend")]
    Legend,
    #[serde(rename = "legend_plus", alias = "legendplus")]
    LegendPlus,
}

impl VrResolutionPreset {
    pub const ALL: [Self; 8] = [
        Self::Smooth,
        Self::Sd,
        Self::Hd,
        Self::Uhd,
        Self::Ultra,
        Self::UltraPlus,
        Self::Legend,
        Self::LegendPlus,
    ];

    pub const fn eye_pixels(self) -> u32 {
        match self {
            Self::Smooth => 1728,
            Self::Sd => 1920,
            Self::Hd => 2208,
            Self::Uhd => 2592,
            Self::Ultra => 3120,
            Self::UltraPlus => 3480,
            Self::Legend => 4320,
            Self::LegendPlus => 5184,
        }
    }

    pub const fn eye_extent(self) -> (u32, u32) {
        let px = self.eye_pixels();
        (px, px)
    }

    pub const fn default_bitrate_mbps(self) -> u16 {
        match self {
            Self::Smooth => 20,
            Self::Sd => 60,
            Self::Hd => 100,
            Self::Uhd | Self::Ultra | Self::UltraPlus | Self::Legend | Self::LegendPlus => 150,
        }
    }

    /// 原生定义：`超高清 / 超高清+ / 传奇 / 传奇+` 选择前须先拦截弹「高画质风险提示」确认窗。
    pub const fn is_high_quality_risk(self) -> bool {
        matches!(
            self,
            Self::Ultra | Self::UltraPlus | Self::Legend | Self::LegendPlus
        )
    }

    /// 当编码方式为 AVC (H.264) 且清晰度非流畅/标清时，码率上限放开至 1000 Mbps。
    pub const fn allows_1000_mbps_for_avc(self) -> bool {
        !matches!(self, Self::Smooth | Self::Sd)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Smooth => "Smooth",
            Self::Sd => "SD",
            Self::Hd => "HD",
            Self::Uhd => "Ultra HD",
            Self::Ultra => "Super HD",
            Self::UltraPlus => "Super HD+",
            Self::Legend => "Legend",
            Self::LegendPlus => "Legend+",
        }
    }

    /// 官方 Windows PICO Connect / PICO Streaming Service 配置键名（`app.asar` `function dp(e)`：2592 档为 `"ultra"`，3120 档为 `"uhd"`）。
    pub const fn official_wire_key(self) -> &'static str {
        match self {
            Self::Smooth => "smooth",
            Self::Sd => "sd",
            Self::Hd => "hd",
            Self::Uhd => "ultra",
            Self::Ultra => "uhd",
            Self::UltraPlus => "uhdplus",
            Self::Legend => "legend",
            Self::LegendPlus => "legendplus",
        }
    }

    pub const fn gpu_recommendation(self) -> &'static str {
        match self {
            Self::Smooth => "GTX 1070 / RX 5500-XT",
            Self::Sd => "RTX 2070 / RX 5700-XT",
            Self::Hd => "RTX 3070 / RX 6800-XT",
            Self::Uhd => "RTX 3090 / RX 6950-XT",
            Self::Ultra | Self::UltraPlus | Self::Legend | Self::LegendPlus => {
                "RTX 4090 / RX 7900-XTX"
            }
        }
    }
}

/// 原生 Windows PICO Connect v20.6.7.8 游戏显示 4 档编码方式偏好。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VrCodecPreference {
    #[default]
    #[serde(rename = "avc")]
    Avc,
    #[serde(rename = "hevc")]
    Hevc,
    #[serde(rename = "hevc10")]
    Hevc10Bit,
    #[serde(rename = "av1")]
    Av1,
}

impl VrCodecPreference {
    pub const ALL: [Self; 4] = [Self::Avc, Self::Hevc, Self::Hevc10Bit, Self::Av1];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Avc => "AVC (H.264)",
            Self::Hevc => "HEVC (H.265)",
            Self::Hevc10Bit => "HEVC (H.265 - 10bit)",
            Self::Av1 => "AV1",
        }
    }

    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::Hevc10Bit => 10,
            Self::Avc | Self::Hevc | Self::Av1 => 8,
        }
    }
}

/// 计算指定清晰度档位与编码方式组合允许的最大 VR 码率上限（Mbps）。
pub const fn max_vr_bitrate_mbps(preset: VrResolutionPreset, codec: VrCodecPreference) -> u16 {
    if matches!(codec, VrCodecPreference::Avc) && preset.allows_1000_mbps_for_avc() {
        MAX_VR_BITRATE_AVC_HIGH_MBPS
    } else {
        MAX_VR_BITRATE_STANDARD_MBPS
    }
}

/// 将任意原始码率值裁剪至当前 `(清晰度, 编码方式)` 允许的合法区间（Mbps）。
pub const fn clamp_vr_bitrate_mbps(
    preset: VrResolutionPreset,
    codec: VrCodecPreference,
    raw_mbps: u16,
) -> u16 {
    let max_val = max_vr_bitrate_mbps(preset, codec);
    if raw_mbps < MIN_VR_BITRATE_MBPS {
        MIN_VR_BITRATE_MBPS
    } else if raw_mbps > max_val {
        max_val
    } else {
        raw_mbps
    }
}

/// 严格校验指定 `(清晰度, 编码方式)` 组合下的 VR 码率是否在合法区间内。
pub fn validate_vr_bitrate_mbps(
    preset: VrResolutionPreset,
    codec: VrCodecPreference,
    mbps: u16,
) -> Result<u16, ProtocolError> {
    let max_val = max_vr_bitrate_mbps(preset, codec);
    if mbps < MIN_VR_BITRATE_MBPS || mbps > max_val {
        return Err(ProtocolError::InvalidConfigValue {
            field: "game.bitrateMbps",
            detail: format!(
                "bitrate {mbps} Mbps for preset '{}' + codec '{}' exceeds valid range [{MIN_VR_BITRATE_MBPS}, {max_val}]",
                preset.label(),
                codec.label()
            ),
        });
    }
    Ok(mbps)
}

/// 按 8 档清晰度各自独立记忆的 VR 游戏码率表（单位：Mbps；全部字段带 `#[serde(default)]` 向后兼容旧配置）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VrBitrateByPreset {
    #[serde(default = "default_bitrate_smooth")]
    pub smooth: u16,
    #[serde(default = "default_bitrate_sd")]
    pub sd: u16,
    #[serde(default = "default_bitrate_hd")]
    pub hd: u16,
    #[serde(default = "default_bitrate_uhd_and_above")]
    pub uhd: u16,
    #[serde(default = "default_bitrate_uhd_and_above")]
    pub ultra: u16,
    #[serde(default = "default_bitrate_uhd_and_above", alias = "uhdplus")]
    pub ultra_plus: u16,
    #[serde(default = "default_bitrate_uhd_and_above")]
    pub legend: u16,
    #[serde(default = "default_bitrate_uhd_and_above", alias = "legendplus")]
    pub legend_plus: u16,
}

impl Default for VrBitrateByPreset {
    fn default() -> Self {
        Self {
            smooth: default_bitrate_smooth(),
            sd: default_bitrate_sd(),
            hd: default_bitrate_hd(),
            uhd: default_bitrate_uhd_and_above(),
            ultra: default_bitrate_uhd_and_above(),
            ultra_plus: default_bitrate_uhd_and_above(),
            legend: default_bitrate_uhd_and_above(),
            legend_plus: default_bitrate_uhd_and_above(),
        }
    }
}

impl VrBitrateByPreset {
    pub const fn get(&self, preset: VrResolutionPreset) -> u16 {
        match preset {
            VrResolutionPreset::Smooth => self.smooth,
            VrResolutionPreset::Sd => self.sd,
            VrResolutionPreset::Hd => self.hd,
            VrResolutionPreset::Uhd => self.uhd,
            VrResolutionPreset::Ultra => self.ultra,
            VrResolutionPreset::UltraPlus => self.ultra_plus,
            VrResolutionPreset::Legend => self.legend,
            VrResolutionPreset::LegendPlus => self.legend_plus,
        }
    }

    pub fn set(&mut self, preset: VrResolutionPreset, mbps: u16) {
        match preset {
            VrResolutionPreset::Smooth => self.smooth = mbps,
            VrResolutionPreset::Sd => self.sd = mbps,
            VrResolutionPreset::Hd => self.hd = mbps,
            VrResolutionPreset::Uhd => self.uhd = mbps,
            VrResolutionPreset::Ultra => self.ultra = mbps,
            VrResolutionPreset::UltraPlus => self.ultra_plus = mbps,
            VrResolutionPreset::Legend => self.legend = mbps,
            VrResolutionPreset::LegendPlus => self.legend_plus = mbps,
        }
    }

    pub fn clamp_for(&mut self, preset: VrResolutionPreset, codec: VrCodecPreference) -> u16 {
        let clamped = clamp_vr_bitrate_mbps(preset, codec, self.get(preset));
        self.set(preset, clamped);
        clamped
    }

    pub fn validate(
        &self,
        active_preset: VrResolutionPreset,
        active_codec: VrCodecPreference,
    ) -> Result<(), ProtocolError> {
        for preset in VrResolutionPreset::ALL {
            let val = self.get(preset);
            let abs_max = if preset.allows_1000_mbps_for_avc() {
                MAX_VR_BITRATE_AVC_HIGH_MBPS
            } else {
                MAX_VR_BITRATE_STANDARD_MBPS
            };
            if val < MIN_VR_BITRATE_MBPS || val > abs_max {
                return Err(ProtocolError::InvalidConfigValue {
                    field: "game.bitrateMbps",
                    detail: format!(
                        "stored bitrate {val} Mbps for preset '{}' exceeds allowed range [{MIN_VR_BITRATE_MBPS}, {abs_max}]",
                        preset.label()
                    ),
                });
            }
        }
        let _ = validate_vr_bitrate_mbps(active_preset, active_codec, self.get(active_preset))?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorMode {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "rec2020")]
    Rec2020,
    #[serde(rename = "hsv1_4")]
    Hsv14,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FaceTrackingPreset {
    Off,
    FaceOnly,
    HybridFtLipsync,
    VrcftCompat,
}

impl FaceTrackingPreset {
    pub const fn to_wire_pair(self) -> (u32, u32) {
        match self {
            Self::Off => (0, 0),
            Self::FaceOnly => (1, 0),
            Self::HybridFtLipsync => (4, 0),
            Self::VrcftCompat => (1, 2),
        }
    }

    pub const fn from_wire_pair(mode: u32, protocol: u32) -> Option<Self> {
        match (mode, protocol) {
            (0, 0) => Some(Self::Off),
            (1, 0) => Some(Self::FaceOnly),
            (4, 0) => Some(Self::HybridFtLipsync),
            (1, 2) => Some(Self::VrcftCompat),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OpenXrRuntimeChoice {
    #[serde(rename = "steamxr")]
    SteamXr,
    #[serde(rename = "openxr")]
    OpenXr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioOutputMode {
    #[serde(rename = "hmd")]
    Hmd,
    #[serde(rename = "pc")]
    Pc,
    #[serde(rename = "both")]
    Both,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChromaHistoryColor {
    pub key_color: [f64; 3],
    pub transparency: f64,
}

/// 阶段 1 实测严格 10 字段 VST 色彩抠像配置（禁止额外包含 `edgeSmoothing`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VstChromaKey {
    pub enabled: bool,
    pub algorithm: u32,
    pub key_color: [f64; 3],
    pub similarity: f64,
    pub smoothness: f64,
    pub spill: f64,
    pub saturation_guard: f64,
    pub sv_weight: f64,
    pub transparency: f64,
    pub history_colors: Vec<ChromaHistoryColor>,
}

impl Default for VstChromaKey {
    fn default() -> Self {
        Self {
            enabled: false,
            algorithm: 3,
            key_color: [0.0, 1.0, 0.0],
            similarity: 0.3,
            smoothness: 0.1,
            spill: 0.1,
            saturation_guard: 0.2,
            sv_weight: 0.5,
            transparency: 1.0,
            history_colors: Vec::new(),
        }
    }
}

impl VstChromaKey {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        validate_rgb_unit("game.vstChromaKey.keyColor", &self.key_color)?;
        validate_f64_range("game.vstChromaKey.similarity", self.similarity, 0.0, 0.6)?;
        validate_f64_range("game.vstChromaKey.smoothness", self.smoothness, 0.0001, 0.3)?;
        validate_f64_range("game.vstChromaKey.spill", self.spill, 0.0, 1.0)?;
        validate_f64_range(
            "game.vstChromaKey.saturationGuard",
            self.saturation_guard,
            0.02,
            1.0,
        )?;
        validate_f64_range("game.vstChromaKey.svWeight", self.sv_weight, 0.0, 1.0)?;
        validate_f64_range(
            "game.vstChromaKey.transparency",
            self.transparency,
            0.0,
            1.0,
        )?;
        if self.history_colors.len() > 10 {
            return Err(ProtocolError::InvalidConfigValue {
                field: "game.vstChromaKey.historyColors",
                detail: format!(
                    "history color count {} exceeds limit 10",
                    self.history_colors.len()
                ),
            });
        }
        for item in &self.history_colors {
            validate_rgb_unit("game.vstChromaKey.historyColors.keyColor", &item.key_color)?;
            validate_f64_range(
                "game.vstChromaKey.historyColors.transparency",
                item.transparency,
                0.0,
                1.0,
            )?;
        }
        Ok(())
    }
}

pub fn sharpen_ui_pct_to_wire(ui_pct: u8) -> Result<f64, ProtocolError> {
    if ui_pct > 100 {
        return Err(ProtocolError::InvalidConfigValue {
            field: "sharpenRate",
            detail: format!("UI percentage {ui_pct} out of range 0..=100"),
        });
    }
    if ui_pct < 95 {
        Ok(round_decimals(f64::from(ui_pct) / 100.0, 2))
    } else {
        Ok(0.95)
    }
}

pub fn sharpen_wire_to_ui_pct(wire_rate: f64) -> Result<u8, ProtocolError> {
    validate_f64_range("sharpenRate", wire_rate, 0.0, 1.0)?;
    let clamped = wire_rate.min(0.95);
    Ok((clamped * 100.0).round() as u8)
}

pub fn clamp_desktop_mipmap_bias(bias: f64) -> Result<f64, ProtocolError> {
    if !bias.is_finite() {
        return Err(ProtocolError::InvalidConfigValue {
            field: "desktop.mipmapBias",
            detail: "non-finite floating-point value".to_owned(),
        });
    }
    Ok(round_decimals(bias.clamp(-1.0, 0.5), 4))
}

pub fn gamma_ui_to_wire(ui_gamma: f64, dp_vr: bool) -> Result<f64, ProtocolError> {
    validate_f64_range("game.gamma", ui_gamma, 0.50, 1.50)?;
    if dp_vr {
        Ok(round_decimals(ui_gamma, 4))
    } else {
        Ok(round_decimals(ui_gamma * 0.9, 4))
    }
}

pub fn gamma_wire_to_ui(wire_gamma: f64, dp_vr: bool) -> Result<f64, ProtocolError> {
    if !wire_gamma.is_finite() {
        return Err(ProtocolError::InvalidConfigValue {
            field: "game.gamma",
            detail: "non-finite floating-point value".to_owned(),
        });
    }
    let ui = if dp_vr { wire_gamma } else { wire_gamma / 0.9 };
    let rounded = round_decimals(ui, 2);
    validate_f64_range("game.gamma", rounded, 0.50, 1.50)?;
    Ok(rounded)
}

pub fn controller_sensitivity_ui_to_wire(ui_pct: u8) -> Result<u8, ProtocolError> {
    if ui_pct > 100 {
        return Err(ProtocolError::InvalidConfigValue {
            field: "game.controllerSensitivity",
            detail: format!("UI percentage {ui_pct} out of range 0..=100"),
        });
    }
    Ok((0.5 * f64::from(ui_pct)).round() as u8)
}

pub fn controller_sensitivity_wire_to_ui(wire_val: u8) -> Result<u8, ProtocolError> {
    if wire_val > 50 {
        return Err(ProtocolError::InvalidConfigValue {
            field: "game.controllerSensitivity",
            detail: format!("wire value {wire_val} out of range 0..=50"),
        });
    }
    Ok(wire_val * 2)
}
