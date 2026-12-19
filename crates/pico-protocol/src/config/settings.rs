use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;

use super::peer_patch::PeerConfigPatch;
use super::presets::{
    AudioOutputMode, COLOR_MODE_NONE_LINKED_UI_GAMMA, ColorMode, DEFAULT_AUDIO_MIC_VOLUME_PCT,
    FaceTrackingPreset, MAX_AUDIO_MIC_VOLUME_PCT, VrBitrateByPreset, VrCodecPreference,
    VrResolutionPreset, VstChromaKey, clamp_audio_mic_volume_pct, clamp_vr_bitrate_mbps,
    controller_sensitivity_ui_to_wire, gamma_ui_to_wire, max_vr_bitrate_mbps,
    sharpen_ui_pct_to_wire, validate_audio_mic_volume_pct,
};
use super::validate_f64_range;

const fn default_true() -> bool {
    true
}

const fn default_audio_mic_volume_pct() -> u8 {
    DEFAULT_AUDIO_MIC_VOLUME_PCT
}

fn deserialize_clamped_audio_mic_volume_pct<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = i64::deserialize(deserializer)?;
    Ok(raw.clamp(0, i64::from(MAX_AUDIO_MIC_VOLUME_PCT)) as u8)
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
