use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::ProtocolError;

pub const COLOR_MODE_NONE_LINKED_UI_GAMMA: f64 = 1.11;
pub const MIN_VR_BITRATE_MBPS: u16 = 20;
pub const MAX_VR_BITRATE_STANDARD_MBPS: u16 = 600;
pub const MAX_VR_BITRATE_AVC_HIGH_MBPS: u16 = 1000;
pub const DEFAULT_AUDIO_MIC_VOLUME_PCT: u8 = 50;
pub const MAX_AUDIO_MIC_VOLUME_PCT: u8 = 100;

const fn default_true() -> bool {
    true
}

const fn default_audio_mic_volume_pct() -> u8 {
    DEFAULT_AUDIO_MIC_VOLUME_PCT
}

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

fn deserialize_clamped_audio_mic_volume_pct<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = i64::deserialize(deserializer)?;
    Ok(raw.clamp(0, i64::from(MAX_AUDIO_MIC_VOLUME_PCT)) as u8)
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

/// 完整覆盖阶段 1 实证 19 组串流参数的配置模型。
///
/// `developer_mode`、`alpha_enabled`、`depth_enabled` 彼此独立无损保留。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamingSettings {
    pub desktop_sharpen_pct: u8,
    pub desktop_mipmap_bias: f64,
    pub desktop_clipboard: bool,

    pub game_performance_panel: bool,
    #[serde(default)]
    pub game_resolution: VrResolutionPreset,
    #[serde(default)]
    pub game_bitrate: VrBitrateByPreset,
    #[serde(default)]
    pub game_codec: VrCodecPreference,
    #[serde(default = "default_true")]
    pub game_frame_buffer: bool,
    pub game_asw: bool,
    pub game_sharpen_pct: u8,
    pub game_super_resolution: bool,
    pub game_gamma_ui: f64,
    pub game_color_mode: ColorMode,
    pub developer_mode: bool,
    pub alpha_enabled: bool,
    pub depth_enabled: bool,
    pub vst_chroma_key: Option<VstChromaKey>,
    pub game_hand_tracking: bool,
    pub game_controller_sensitivity_pct: u8,
    pub game_face_tracking: FaceTrackingPreset,
    pub game_auto_bitrate: bool,

    pub audio_desktop_spatial_enabled: bool,
    pub audio_mic_enabled: bool,
    #[serde(
        default = "default_audio_mic_volume_pct",
        deserialize_with = "deserialize_clamped_audio_mic_volume_pct"
    )]
    pub audio_mic_volume_pct: u8,
    pub audio_output: AudioOutputMode,
}

impl Default for StreamingSettings {
    fn default() -> Self {
        Self {
            desktop_sharpen_pct: 0,
            desktop_mipmap_bias: -0.25,
            desktop_clipboard: false,
            game_performance_panel: false,
            game_resolution: VrResolutionPreset::default(),
            game_bitrate: VrBitrateByPreset::default(),
            game_codec: VrCodecPreference::default(),
            game_frame_buffer: true,
            game_asw: false,
            game_sharpen_pct: 75,
            game_super_resolution: false,
            game_gamma_ui: 1.00,
            game_color_mode: ColorMode::Default,
            developer_mode: false,
            alpha_enabled: false,
            depth_enabled: false,
            vst_chroma_key: None,
            game_hand_tracking: false,
            game_controller_sensitivity_pct: 50,
            game_face_tracking: FaceTrackingPreset::Off,
            game_auto_bitrate: true,
            audio_desktop_spatial_enabled: true,
            audio_mic_enabled: true,
            audio_mic_volume_pct: DEFAULT_AUDIO_MIC_VOLUME_PCT,
            audio_output: AudioOutputMode::Both,
        }
    }
}

impl StreamingSettings {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        let _ = sharpen_ui_pct_to_wire(self.desktop_sharpen_pct)?;
        validate_f64_range("desktop.mipmapBias", self.desktop_mipmap_bias, -1.0, 0.5)?;
        self.game_bitrate
            .validate(self.game_resolution, self.game_codec)?;
        let _ = sharpen_ui_pct_to_wire(self.game_sharpen_pct)?;
        let _ = gamma_ui_to_wire(self.game_gamma_ui, false)?;
        let _ = controller_sensitivity_ui_to_wire(self.game_controller_sensitivity_pct)?;
        let _ = validate_audio_mic_volume_pct(self.audio_mic_volume_pct)?;
        if let Some(chroma) = &self.vst_chroma_key {
            chroma.validate()?;
        }
        Ok(())
    }

    pub fn set_audio_mic_volume_pct(&mut self, raw_pct: u8) -> u8 {
        let clamped = clamp_audio_mic_volume_pct(raw_pct);
        self.audio_mic_volume_pct = clamped;
        clamped
    }

    pub const fn max_active_game_bitrate_mbps(&self) -> u16 {
        max_vr_bitrate_mbps(self.game_resolution, self.game_codec)
    }

    pub const fn active_game_bitrate_mbps(&self) -> u16 {
        clamp_vr_bitrate_mbps(
            self.game_resolution,
            self.game_codec,
            self.game_bitrate.get(self.game_resolution),
        )
    }

    pub fn set_active_game_bitrate_mbps(&mut self, raw_mbps: u16) -> u16 {
        let clamped = clamp_vr_bitrate_mbps(self.game_resolution, self.game_codec, raw_mbps);
        self.game_bitrate.set(self.game_resolution, clamped);
        clamped
    }

    pub fn set_game_resolution_and_clamp(&mut self, preset: VrResolutionPreset) -> u16 {
        self.game_resolution = preset;
        self.game_bitrate.clamp_for(preset, self.game_codec)
    }

    pub fn set_game_codec_and_clamp(&mut self, codec: VrCodecPreference) -> u16 {
        self.game_codec = codec;
        self.game_bitrate.clamp_for(self.game_resolution, codec)
    }

    /// 判断「游戏显示」13 项控件（含 8 档各自记忆码率）是否全部等于默认值。
    pub fn is_game_display_default(&self) -> bool {
        let def = Self::default();
        let vst_is_default = self
            .vst_chroma_key
            .as_ref()
            .is_none_or(|c| !c.enabled && *c == VstChromaKey::default());
        self.game_resolution == def.game_resolution
            && self.game_bitrate == def.game_bitrate
            && self.game_codec == def.game_codec
            && self.game_asw == def.game_asw
            && self.game_color_mode == def.game_color_mode
            && self.game_frame_buffer == def.game_frame_buffer
            && self.game_sharpen_pct == def.game_sharpen_pct
            && self.game_super_resolution == def.game_super_resolution
            && (self.game_gamma_ui - def.game_gamma_ui).abs() < 1e-9
            && vst_is_default
            && self.game_face_tracking == def.game_face_tracking
            && self.game_controller_sensitivity_pct == def.game_controller_sensitivity_pct
            && self.game_hand_tracking == def.game_hand_tracking
    }

    /// 仅重置「游戏显示」13 项控件及全部 8 档清晰度记忆码率，不影响桌面/音频/通用/实验室设置。
    pub fn reset_game_display_defaults(&mut self) {
        let def = Self::default();
        self.game_resolution = def.game_resolution;
        self.game_bitrate = def.game_bitrate;
        self.game_codec = def.game_codec;
        self.game_asw = def.game_asw;
        self.game_color_mode = def.game_color_mode;
        self.game_frame_buffer = def.game_frame_buffer;
        self.game_sharpen_pct = def.game_sharpen_pct;
        self.game_super_resolution = def.game_super_resolution;
        self.game_gamma_ui = def.game_gamma_ui;
        self.vst_chroma_key = None;
        self.game_face_tracking = def.game_face_tracking;
        self.game_controller_sensitivity_pct = def.game_controller_sensitivity_pct;
        self.game_hand_tracking = def.game_hand_tracking;
    }

    /// 判断「音频」可编辑项是否全部等于 Windows 默认值。
    pub fn is_audio_default(&self) -> bool {
        let def = Self::default();
        self.audio_mic_enabled == def.audio_mic_enabled
            && self.audio_mic_volume_pct == def.audio_mic_volume_pct
            && self.audio_desktop_spatial_enabled == def.audio_desktop_spatial_enabled
            && self.audio_output == def.audio_output
    }

    /// 重置「音频」可编辑项为 Windows 默认值。
    pub fn reset_audio_defaults(&mut self) {
        let def = Self::default();
        self.audio_mic_enabled = def.audio_mic_enabled;
        self.audio_mic_volume_pct = def.audio_mic_volume_pct;
        self.audio_desktop_spatial_enabled = def.audio_desktop_spatial_enabled;
        self.audio_output = def.audio_output;
    }

    pub fn apply_peer_patches(&mut self, patches: &[PeerConfigPatch]) {
        for patch in patches {
            match patch {
                PeerConfigPatch::DesktopSharpenPct(v) => self.desktop_sharpen_pct = *v,
                PeerConfigPatch::DesktopMipmapBias(v) => self.desktop_mipmap_bias = *v,
                PeerConfigPatch::DesktopClipboard(v) => self.desktop_clipboard = *v,
                PeerConfigPatch::GamePerformancePanel(v) => self.game_performance_panel = *v,
                PeerConfigPatch::GameAsw(v) => self.game_asw = *v,
                PeerConfigPatch::GameSharpenPct(v) => self.game_sharpen_pct = *v,
                PeerConfigPatch::GameSuperResolution(v) => self.game_super_resolution = *v,
                PeerConfigPatch::GameGammaUi(v) => self.game_gamma_ui = *v,
                PeerConfigPatch::GameColorMode(v) => {
                    self.game_color_mode = *v;
                    if *v == ColorMode::None {
                        self.game_gamma_ui = COLOR_MODE_NONE_LINKED_UI_GAMMA;
                    }
                }
                PeerConfigPatch::DeveloperMode(v) => self.developer_mode = *v,
                PeerConfigPatch::AlphaEnabled(v) => self.alpha_enabled = *v,
                PeerConfigPatch::DepthEnabled(v) => self.depth_enabled = *v,
                PeerConfigPatch::VstChromaKey(v) => self.vst_chroma_key = Some(v.clone()),
                PeerConfigPatch::GameHandTracking(v) => self.game_hand_tracking = *v,
                PeerConfigPatch::GameControllerSensitivityPct(v) => {
                    self.game_controller_sensitivity_pct = *v;
                }
                PeerConfigPatch::GameFaceTracking(v) => self.game_face_tracking = *v,
                PeerConfigPatch::GameRuntime(_) => {}
                PeerConfigPatch::GameAutoBitrate(v) => self.game_auto_bitrate = *v,
                PeerConfigPatch::AudioDesktopSpatialEnabled(v) => {
                    self.audio_desktop_spatial_enabled = *v;
                }
                PeerConfigPatch::AudioMicEnabled(v) => self.audio_mic_enabled = *v,
                PeerConfigPatch::AudioMicVolumePct(v) => {
                    self.audio_mic_volume_pct = clamp_audio_mic_volume_pct(*v);
                }
                PeerConfigPatch::AudioOutput(v) => self.audio_output = *v,
            }
        }
    }

    /// 对比新旧 `StreamingSettings`，输出全部变更对应的增量 [`PeerConfigPatch`] 列表。
    pub fn diff_patches(&self, newer: &Self) -> Vec<PeerConfigPatch> {
        let mut patches = Vec::new();
        if self.desktop_sharpen_pct != newer.desktop_sharpen_pct {
            patches.push(PeerConfigPatch::DesktopSharpenPct(
                newer.desktop_sharpen_pct,
            ));
        }
        if (self.desktop_mipmap_bias - newer.desktop_mipmap_bias).abs() > 1e-9 {
            patches.push(PeerConfigPatch::DesktopMipmapBias(
                newer.desktop_mipmap_bias,
            ));
        }
        if self.desktop_clipboard != newer.desktop_clipboard {
            patches.push(PeerConfigPatch::DesktopClipboard(newer.desktop_clipboard));
        }
        if self.game_performance_panel != newer.game_performance_panel {
            patches.push(PeerConfigPatch::GamePerformancePanel(
                newer.game_performance_panel,
            ));
        }
        if self.game_asw != newer.game_asw {
            patches.push(PeerConfigPatch::GameAsw(newer.game_asw));
        }
        if self.game_sharpen_pct != newer.game_sharpen_pct {
            patches.push(PeerConfigPatch::GameSharpenPct(newer.game_sharpen_pct));
        }
        if self.game_super_resolution != newer.game_super_resolution {
            patches.push(PeerConfigPatch::GameSuperResolution(
                newer.game_super_resolution,
            ));
        }
        if self.game_color_mode != newer.game_color_mode {
            patches.push(PeerConfigPatch::GameColorMode(newer.game_color_mode));
        }
        if (self.game_gamma_ui - newer.game_gamma_ui).abs() > 1e-9
            && !(self.game_color_mode != newer.game_color_mode
                && newer.game_color_mode == ColorMode::None)
        {
            patches.push(PeerConfigPatch::GameGammaUi(newer.game_gamma_ui));
        }
        if self.developer_mode != newer.developer_mode {
            patches.push(PeerConfigPatch::DeveloperMode(newer.developer_mode));
        }
        if self.alpha_enabled != newer.alpha_enabled {
            patches.push(PeerConfigPatch::AlphaEnabled(newer.alpha_enabled));
        }
        if self.depth_enabled != newer.depth_enabled {
            patches.push(PeerConfigPatch::DepthEnabled(newer.depth_enabled));
        }
        if self.vst_chroma_key != newer.vst_chroma_key
            && let Some(chroma) = &newer.vst_chroma_key
        {
            patches.push(PeerConfigPatch::VstChromaKey(chroma.clone()));
        }
        if self.game_hand_tracking != newer.game_hand_tracking {
            patches.push(PeerConfigPatch::GameHandTracking(newer.game_hand_tracking));
        }
        if self.game_controller_sensitivity_pct != newer.game_controller_sensitivity_pct {
            patches.push(PeerConfigPatch::GameControllerSensitivityPct(
                newer.game_controller_sensitivity_pct,
            ));
        }
        if self.game_face_tracking != newer.game_face_tracking {
            patches.push(PeerConfigPatch::GameFaceTracking(newer.game_face_tracking));
        }
        if self.game_auto_bitrate != newer.game_auto_bitrate {
            patches.push(PeerConfigPatch::GameAutoBitrate(newer.game_auto_bitrate));
        }
        if self.audio_desktop_spatial_enabled != newer.audio_desktop_spatial_enabled {
            patches.push(PeerConfigPatch::AudioDesktopSpatialEnabled(
                newer.audio_desktop_spatial_enabled,
            ));
        }
        if self.audio_mic_enabled != newer.audio_mic_enabled {
            patches.push(PeerConfigPatch::AudioMicEnabled(newer.audio_mic_enabled));
        }
        if self.audio_mic_volume_pct != newer.audio_mic_volume_pct {
            patches.push(PeerConfigPatch::AudioMicVolumePct(
                newer.audio_mic_volume_pct,
            ));
        }
        if self.audio_output != newer.audio_output {
            patches.push(PeerConfigPatch::AudioOutput(newer.audio_output));
        }
        patches
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VerificationMode {
    Guest,
    SameAccount,
}

/// 宿主机私有鉴权与连接策略（远端 JSON 物理不可修改）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConnectPolicy {
    pub verification_mode: VerificationMode,
    pub account_user_id: Option<String>,
    pub confirm_wireless_connect: bool,
    pub auto_connect: bool,
    pub auto_km_reverse_control: bool,
}

impl Default for HostConnectPolicy {
    fn default() -> Self {
        Self {
            verification_mode: VerificationMode::Guest,
            account_user_id: None,
            confirm_wireless_connect: true,
            auto_connect: false,
            auto_km_reverse_control: false,
        }
    }
}

/// 头显远端允许修改的串流参数补丁枚举（类型定义中物理不含任何 `connect.*` 变体）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PeerConfigPatch {
    DesktopSharpenPct(u8),
    DesktopMipmapBias(f64),
    DesktopClipboard(bool),
    GamePerformancePanel(bool),
    GameAsw(bool),
    GameSharpenPct(u8),
    GameSuperResolution(bool),
    GameGammaUi(f64),
    GameColorMode(ColorMode),
    DeveloperMode(bool),
    AlphaEnabled(bool),
    DepthEnabled(bool),
    VstChromaKey(VstChromaKey),
    GameHandTracking(bool),
    GameControllerSensitivityPct(u8),
    GameFaceTracking(FaceTrackingPreset),
    GameRuntime(OpenXrRuntimeChoice),
    GameAutoBitrate(bool),
    AudioDesktopSpatialEnabled(bool),
    AudioMicEnabled(bool),
    AudioMicVolumePct(u8),
    AudioOutput(AudioOutputMode),
}

impl PeerConfigPatch {
    pub fn encode_incremental_wire_json(&self) -> Result<String, ProtocolError> {
        self.encode_incremental_wire_json_for_mode(false)
    }

    pub fn encode_incremental_wire_json_for_mode(
        &self,
        is_dp_vr: bool,
    ) -> Result<String, ProtocolError> {
        let obj = match self {
            Self::DesktopSharpenPct(pct) => {
                let wire = sharpen_ui_pct_to_wire(*pct)?;
                json!({ "desktop": { "sharpenRate": format_clean_number(wire) } })
            }
            Self::DesktopMipmapBias(bias) => {
                let wire = clamp_desktop_mipmap_bias(*bias)?;
                json!({ "desktop": { "mipmapBias": format_clean_number(wire) } })
            }
            Self::DesktopClipboard(enabled) => {
                json!({ "desktop": { "clipboard": enabled } })
            }
            Self::GamePerformancePanel(enabled) => {
                json!({ "game": { "performancePanel": enabled } })
            }
            Self::GameAsw(enabled) => {
                json!({ "game": { "asw": enabled } })
            }
            Self::GameSharpenPct(pct) => {
                let wire = sharpen_ui_pct_to_wire(*pct)?;
                json!({ "game": { "sharpenRate": format_clean_number(wire) } })
            }
            Self::GameSuperResolution(enabled) => {
                json!({ "game": { "superResolution": enabled } })
            }
            Self::GameGammaUi(ui_gamma) => {
                let wire = gamma_ui_to_wire(*ui_gamma, is_dp_vr)?;
                json!({ "game": { "gamma": format_clean_number(wire) } })
            }
            Self::GameColorMode(mode) => {
                if *mode == ColorMode::None {
                    let linked_gamma = gamma_ui_to_wire(COLOR_MODE_NONE_LINKED_UI_GAMMA, is_dp_vr)?;
                    json!({
                        "game": {
                            "colorMode": mode,
                            "gamma": format_clean_number(linked_gamma)
                        }
                    })
                } else {
                    json!({ "game": { "colorMode": mode } })
                }
            }
            Self::DeveloperMode(enabled) => {
                json!({ "game": { "developerMode": enabled } })
            }
            Self::AlphaEnabled(enabled) => {
                json!({ "game": { "alpha_extension": enabled } })
            }
            Self::DepthEnabled(enabled) => {
                json!({ "game": { "depth_extension": enabled } })
            }
            Self::VstChromaKey(chroma) => {
                chroma.validate()?;
                json!({ "game": { "vstChromaKey": chroma } })
            }
            Self::GameHandTracking(enabled) => {
                json!({ "game": { "handTracking": enabled } })
            }
            Self::GameControllerSensitivityPct(pct) => {
                let wire = controller_sensitivity_ui_to_wire(*pct)?;
                json!({ "game": { "controllerSensitivity": wire } })
            }
            Self::GameFaceTracking(preset) => {
                let (mode, proto) = preset.to_wire_pair();
                json!({
                    "game": {
                        "faceTrackingMode": mode,
                        "faceTrackingTransferProtocol": proto
                    }
                })
            }
            Self::GameRuntime(rt) => {
                json!({ "game": { "runtime": rt } })
            }
            Self::GameAutoBitrate(enabled) => {
                json!({ "game": { "autoBitrate": enabled } })
            }
            Self::AudioDesktopSpatialEnabled(enabled) => {
                json!({ "audio": { "desktopSpatialAudioEnabled": enabled } })
            }
            Self::AudioMicEnabled(enabled) => {
                json!({ "audio": { "mic": enabled } })
            }
            Self::AudioMicVolumePct(pct) => {
                json!({ "audio": { "micVolume": clamp_audio_mic_volume_pct(*pct) } })
            }
            Self::AudioOutput(output) => {
                json!({ "audio": { "output": output } })
            }
        };
        Ok(serde_json::to_string(&obj)?)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IgnoredConnectFields {
    pub fields: Vec<String>,
}

impl IgnoredConnectFields {
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn contains(&self, field_path: &str) -> bool {
        self.fields.iter().any(|f| f == field_path)
    }
}

pub fn parse_peer_config_json(
    raw_json: &str,
) -> Result<(Vec<PeerConfigPatch>, IgnoredConnectFields), ProtocolError> {
    let root: Value = serde_json::from_str(raw_json)?;
    let root_obj = root
        .as_object()
        .ok_or_else(|| ProtocolError::InvalidConfigValue {
            field: "root",
            detail: "ChangeConfigEvent top-level JSON must be an object".to_owned(),
        })?;

    let mut patches = Vec::new();
    let mut ignored = IgnoredConnectFields::default();

    if let Some(connect_val) = root_obj.get("connect") {
        if let Some(connect_obj) = connect_val.as_object() {
            for key in connect_obj.keys() {
                ignored.fields.push(format!("connect.{key}"));
            }
        } else {
            ignored.fields.push("connect".to_owned());
        }
    }

    for (top_key, _) in root_obj {
        if let Some(sub) = top_key.strip_prefix("connect.") {
            ignored.fields.push(format!("connect.{sub}"));
        }
    }

    if let Some(desktop_val) = root_obj.get("desktop") {
        let desktop = expect_object("desktop", desktop_val)?;
        if let Some(v) = desktop.get("sharpenRate") {
            let rate = expect_f64("desktop.sharpenRate", v)?;
            patches.push(PeerConfigPatch::DesktopSharpenPct(sharpen_wire_to_ui_pct(
                rate,
            )?));
        }
        if let Some(v) = desktop.get("mipmapBias") {
            let bias = expect_f64("desktop.mipmapBias", v)?;
            patches.push(PeerConfigPatch::DesktopMipmapBias(
                clamp_desktop_mipmap_bias(bias)?,
            ));
        }
        if let Some(v) = desktop.get("clipboard") {
            patches.push(PeerConfigPatch::DesktopClipboard(expect_bool(
                "desktop.clipboard",
                v,
            )?));
        }
    }

    if let Some(game_val) = root_obj.get("game") {
        let game = expect_object("game", game_val)?;
        if let Some(v) = game.get("performancePanel") {
            patches.push(PeerConfigPatch::GamePerformancePanel(expect_bool(
                "game.performancePanel",
                v,
            )?));
        }
        if let Some(v) = game.get("asw") {
            patches.push(PeerConfigPatch::GameAsw(expect_bool("game.asw", v)?));
        }
        if let Some(v) = game.get("sharpenRate") {
            let rate = expect_f64("game.sharpenRate", v)?;
            patches.push(PeerConfigPatch::GameSharpenPct(sharpen_wire_to_ui_pct(
                rate,
            )?));
        }
        if let Some(v) = game.get("superResolution") {
            patches.push(PeerConfigPatch::GameSuperResolution(expect_bool(
                "game.superResolution",
                v,
            )?));
        }
        if let Some(v) = game.get("colorMode") {
            let mode: ColorMode = serde_json::from_value(v.clone()).map_err(|_| {
                ProtocolError::InvalidConfigValue {
                    field: "game.colorMode",
                    detail: format!("unknown color mode: {v}"),
                }
            })?;
            patches.push(PeerConfigPatch::GameColorMode(mode));
        }
        if let Some(v) = game.get("gamma") {
            let wire_gamma = expect_f64("game.gamma", v)?;
            patches.push(PeerConfigPatch::GameGammaUi(gamma_wire_to_ui(
                wire_gamma, false,
            )?));
        }
        if let Some(v) = game.get("developerMode") {
            patches.push(PeerConfigPatch::DeveloperMode(expect_bool(
                "game.developerMode",
                v,
            )?));
        }
        if let Some(v) = game.get("alpha_extension") {
            patches.push(PeerConfigPatch::AlphaEnabled(expect_bool(
                "game.alpha_extension",
                v,
            )?));
        }
        if let Some(v) = game.get("depth_extension") {
            patches.push(PeerConfigPatch::DepthEnabled(expect_bool(
                "game.depth_extension",
                v,
            )?));
        }
        if let Some(v) = game.get("vstChromaKey") {
            let chroma: VstChromaKey = serde_json::from_value(v.clone()).map_err(|e| {
                ProtocolError::InvalidConfigValue {
                    field: "game.vstChromaKey",
                    detail: e.to_string(),
                }
            })?;
            chroma.validate()?;
            patches.push(PeerConfigPatch::VstChromaKey(chroma));
        }
        if let Some(v) = game.get("handTracking") {
            patches.push(PeerConfigPatch::GameHandTracking(expect_bool(
                "game.handTracking",
                v,
            )?));
        }
        if let Some(v) = game.get("controllerSensitivity") {
            let raw_u64 = v
                .as_u64()
                .ok_or_else(|| ProtocolError::InvalidConfigValue {
                    field: "game.controllerSensitivity",
                    detail: format!("expected non-negative integer, got {v}"),
                })?;
            let wire_u8 = u8::try_from(raw_u64).map_err(|_| ProtocolError::InvalidConfigValue {
                field: "game.controllerSensitivity",
                detail: format!("wire value {raw_u64} out of range 0..=50"),
            })?;
            patches.push(PeerConfigPatch::GameControllerSensitivityPct(
                controller_sensitivity_wire_to_ui(wire_u8)?,
            ));
        }
        if game.contains_key("faceTrackingMode")
            || game.contains_key("faceTrackingTransferProtocol")
        {
            let mode = game
                .get("faceTrackingMode")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| ProtocolError::InvalidConfigValue {
                    field: "game.faceTrackingMode",
                    detail: "missing or invalid faceTrackingMode".to_owned(),
                })?;
            let protocol = game
                .get("faceTrackingTransferProtocol")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| ProtocolError::InvalidConfigValue {
                    field: "game.faceTrackingTransferProtocol",
                    detail: "missing or invalid faceTrackingTransferProtocol".to_owned(),
                })?;
            let preset = FaceTrackingPreset::from_wire_pair(mode, protocol).ok_or_else(|| {
                ProtocolError::InvalidConfigValue {
                    field: "game.faceTrackingMode",
                    detail: format!("unsupported face tracking combination ({mode}, {protocol})"),
                }
            })?;
            patches.push(PeerConfigPatch::GameFaceTracking(preset));
        }
        if let Some(v) = game.get("runtime") {
            let rt: OpenXrRuntimeChoice = serde_json::from_value(v.clone()).map_err(|_| {
                ProtocolError::InvalidConfigValue {
                    field: "game.runtime",
                    detail: format!("unknown OpenXR runtime choice: {v}"),
                }
            })?;
            patches.push(PeerConfigPatch::GameRuntime(rt));
        }
        if let Some(v) = game.get("autoBitrate") {
            patches.push(PeerConfigPatch::GameAutoBitrate(expect_bool(
                "game.autoBitrate",
                v,
            )?));
        }
    }

    if let Some(audio_val) = root_obj.get("audio") {
        let audio = expect_object("audio", audio_val)?;
        if let Some(v) = audio.get("desktopSpatialAudioEnabled") {
            patches.push(PeerConfigPatch::AudioDesktopSpatialEnabled(expect_bool(
                "audio.desktopSpatialAudioEnabled",
                v,
            )?));
        }
        if let Some(v) = audio.get("mic") {
            patches.push(PeerConfigPatch::AudioMicEnabled(expect_bool(
                "audio.mic",
                v,
            )?));
        }
        if let Some(v) = audio.get("micVolume") {
            let raw = v
                .as_i64()
                .ok_or_else(|| ProtocolError::InvalidConfigValue {
                    field: "audio.micVolume",
                    detail: format!("expected integer, got {v}"),
                })?;
            let clamped = raw.clamp(0, i64::from(MAX_AUDIO_MIC_VOLUME_PCT)) as u8;
            patches.push(PeerConfigPatch::AudioMicVolumePct(clamped));
        }
        if let Some(v) = audio.get("output") {
            let out: AudioOutputMode = serde_json::from_value(v.clone()).map_err(|_| {
                ProtocolError::InvalidConfigValue {
                    field: "audio.output",
                    detail: format!("unknown audio output mode: {v}"),
                }
            })?;
            patches.push(PeerConfigPatch::AudioOutput(out));
        }
    }

    Ok((patches, ignored))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualDisplayDesc {
    pub display_id: String,
    pub width: u32,
    pub height: u32,
    pub frame_rate: u32,
    pub position_x: i32,
    pub position_y: i32,
    pub rotation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BodyTrackerJointEntry {
    pub enable_flag: bool,
    pub joint_type: u32,
}

pub fn default_body_tracker_joints() -> Vec<BodyTrackerJointEntry> {
    const JOINTS: [(u32, bool); 14] = [
        (0, true),
        (1, false),
        (2, false),
        (4, true),
        (5, true),
        (9, true),
        (10, true),
        (11, true),
        (16, false),
        (17, false),
        (18, true),
        (19, true),
        (20, false),
        (21, false),
    ];
    JOINTS
        .iter()
        .map(|&(joint_type, enable_flag)| BodyTrackerJointEntry {
            enable_flag,
            joint_type,
        })
        .collect()
}

pub(crate) fn build_base_desktop_wire_map(
    streaming: &StreamingSettings,
    clean_int_numbers: bool,
) -> Result<Map<String, Value>, ProtocolError> {
    let desktop_sharpen = sharpen_ui_pct_to_wire(streaming.desktop_sharpen_pct)?;
    let desktop_bias = clamp_desktop_mipmap_bias(streaming.desktop_mipmap_bias)?;
    let mut map = Map::new();
    map.insert(
        "clipboard".to_owned(),
        Value::Bool(streaming.desktop_clipboard),
    );
    map.insert(
        "mipmapBias".to_owned(),
        format_wire_number(desktop_bias, clean_int_numbers),
    );
    map.insert(
        "sharpenRate".to_owned(),
        format_wire_number(desktop_sharpen, clean_int_numbers),
    );
    Ok(map)
}

pub(crate) fn build_base_audio_wire_map(streaming: &StreamingSettings) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("bypass".to_owned(), Value::Bool(false));
    map.insert(
        "desktopSpatialAudioEnabled".to_owned(),
        Value::Bool(streaming.audio_desktop_spatial_enabled),
    );
    map.insert("mic".to_owned(), Value::Bool(streaming.audio_mic_enabled));
    map.insert(
        "micVolume".to_owned(),
        Value::from(clamp_audio_mic_volume_pct(streaming.audio_mic_volume_pct)),
    );
    map.insert("output".to_owned(), json!(streaming.audio_output));
    map
}

pub(crate) fn build_base_game_wire_map(
    streaming: &StreamingSettings,
    is_dp_vr: bool,
    include_developer_mode: bool,
    clean_int_numbers: bool,
) -> Result<Map<String, Value>, ProtocolError> {
    let game_sharpen = sharpen_ui_pct_to_wire(streaming.game_sharpen_pct)?;
    let game_gamma = gamma_ui_to_wire(streaming.game_gamma_ui, is_dp_vr)?;
    let game_sensitivity =
        controller_sensitivity_ui_to_wire(streaming.game_controller_sensitivity_pct)?;
    let (face_mode, face_proto) = streaming.game_face_tracking.to_wire_pair();

    let mut game_map = Map::new();
    game_map.insert(
        "alpha_extension".to_owned(),
        Value::Bool(streaming.developer_mode && streaming.alpha_enabled),
    );
    game_map.insert("asw".to_owned(), Value::Bool(streaming.game_asw));
    game_map.insert(
        "autoBitrate".to_owned(),
        Value::Bool(streaming.game_auto_bitrate),
    );
    game_map.insert(
        "bodyTracker".to_owned(),
        serde_json::to_value(default_body_tracker_joints())?,
    );
    game_map.insert(
        "colorMode".to_owned(),
        serde_json::to_value(streaming.game_color_mode)?,
    );
    game_map.insert(
        "controllerSensitivity".to_owned(),
        Value::from(game_sensitivity),
    );
    game_map.insert(
        "depth_extension".to_owned(),
        Value::Bool(streaming.developer_mode && streaming.depth_enabled),
    );
    if include_developer_mode {
        game_map.insert(
            "developerMode".to_owned(),
            Value::Bool(streaming.developer_mode),
        );
    }
    game_map.insert("faceTrackingMode".to_owned(), Value::from(face_mode));
    game_map.insert(
        "faceTrackingTransferProtocol".to_owned(),
        Value::from(face_proto),
    );
    game_map.insert(
        "gamma".to_owned(),
        format_wire_number(game_gamma, clean_int_numbers),
    );
    game_map.insert(
        "handTracking".to_owned(),
        Value::Bool(streaming.game_hand_tracking),
    );
    game_map.insert(
        "performancePanel".to_owned(),
        Value::Bool(streaming.game_performance_panel),
    );
    // S09 / S10 / S10b 实证：全量握手配置 JSON 的 game 对象不下发 `"runtime"` 字段，
    // 确保本机激活 `libopenxr_pico.so`（OpenXr）时头显仍保持标准 SteamVR / VR 串流入口。
    game_map.insert(
        "sharpenRate".to_owned(),
        format_wire_number(game_sharpen, clean_int_numbers),
    );
    game_map.insert(
        "superResolution".to_owned(),
        Value::Bool(streaming.game_super_resolution),
    );
    if let Some(chroma) = &streaming.vst_chroma_key {
        game_map.insert("vstChromaKey".to_owned(), serde_json::to_value(chroma)?);
    }
    Ok(game_map)
}

/// 将无损宿主机配置投影为阶段 1 实测 5 顶层对象 `config_json_string`（非 DP-VR 无线模式）。
pub fn encode_full_wire_config(
    streaming: &StreamingSettings,
    policy: &HostConnectPolicy,
    virtual_displays: &[VirtualDisplayDesc],
) -> Result<String, ProtocolError> {
    encode_full_wire_config_for_mode(streaming, policy, virtual_displays, false)
}

/// 按当前有线 DP-VR / 无线连接形态将无损宿主机配置投影为阶段 1 实测 5 顶层对象 `config_json_string`。
///
/// 仅在此投影点计算线缆 `"alpha_extension": streaming.developer_mode && streaming.alpha_enabled`
/// 与 `"depth_extension": streaming.developer_mode && streaming.depth_enabled`。
pub fn encode_full_wire_config_for_mode(
    streaming: &StreamingSettings,
    policy: &HostConnectPolicy,
    virtual_displays: &[VirtualDisplayDesc],
    is_dp_vr: bool,
) -> Result<String, ProtocolError> {
    streaming.validate()?;

    let (verification, token) = match policy.verification_mode {
        VerificationMode::Guest => (false, String::new()),
        VerificationMode::SameAccount => (
            true,
            policy
                .account_user_id
                .clone()
                .unwrap_or_else(|| "invalid".to_owned()),
        ),
    };

    let audio_map = build_base_audio_wire_map(streaming);
    let desktop_map = build_base_desktop_wire_map(streaming, true)?;
    let game_map = build_base_game_wire_map(streaming, is_dp_vr, true, true)?;

    let full = json!({
        "audio": Value::Object(audio_map),
        "connect": {
            "autoConnect": policy.auto_connect,
            "autoKmReverseControl": policy.auto_km_reverse_control,
            "confirmWirelessConnect": policy.confirm_wireless_connect,
            "token": token,
            "verification": verification,
        },
        "desktop": Value::Object(desktop_map),
        "game": Value::Object(game_map),
        "virtualDisplays": virtual_displays,
    });

    Ok(serde_json::to_string(&full)?)
}

/// 构造连接策略变更的原生 `ChangeConfigEvent` JSON（`{"connect": {...}}`）。
pub fn encode_connect_policy_change_json(
    policy: &HostConnectPolicy,
) -> Result<String, ProtocolError> {
    let verification = policy.verification_mode == VerificationMode::SameAccount;
    let token = if verification {
        policy.account_user_id.as_deref().unwrap_or("")
    } else {
        ""
    };
    let payload = json!({
        "connect": {
            "autoConnect": policy.auto_connect,
            "autoKmReverseControl": policy.auto_km_reverse_control,
            "confirmWirelessConnect": policy.confirm_wireless_connect,
            "token": token,
            "verification": verification,
        }
    });
    Ok(serde_json::to_string(&payload)?)
}

fn expect_object<'a>(
    field: &'static str,
    val: &'a Value,
) -> Result<&'a Map<String, Value>, ProtocolError> {
    val.as_object()
        .ok_or_else(|| ProtocolError::InvalidConfigValue {
            field,
            detail: "expected JSON object".to_owned(),
        })
}

fn expect_bool(field: &'static str, val: &Value) -> Result<bool, ProtocolError> {
    val.as_bool()
        .ok_or_else(|| ProtocolError::InvalidConfigValue {
            field,
            detail: format!("expected boolean, got {val}"),
        })
}

fn expect_f64(field: &'static str, val: &Value) -> Result<f64, ProtocolError> {
    val.as_f64()
        .ok_or_else(|| ProtocolError::InvalidConfigValue {
            field,
            detail: format!("expected number, got {val}"),
        })
}

fn validate_f64_range(
    field: &'static str,
    val: f64,
    min: f64,
    max: f64,
) -> Result<(), ProtocolError> {
    if !val.is_finite() || val < min || val > max {
        return Err(ProtocolError::InvalidConfigValue {
            field,
            detail: format!("value {val} out of allowed range [{min}, {max}]"),
        });
    }
    Ok(())
}

fn validate_rgb_unit(field: &'static str, rgb: &[f64; 3]) -> Result<(), ProtocolError> {
    for &c in rgb {
        validate_f64_range(field, c, 0.0, 1.0)?;
    }
    Ok(())
}

fn round_decimals(v: f64, places: u32) -> f64 {
    let factor = 10_f64.powi(places as i32);
    (v * factor).round() / factor
}

fn format_clean_number(v: f64) -> Value {
    if v == 0.0 {
        json!(0)
    } else if v.fract() == 0.0 && v.abs() < 1e12 {
        json!(v as i64)
    } else {
        json!(v)
    }
}

fn format_wire_number(v: f64, clean_int_numbers: bool) -> Value {
    if clean_int_numbers {
        format_clean_number(v)
    } else {
        Value::from(v)
    }
}
