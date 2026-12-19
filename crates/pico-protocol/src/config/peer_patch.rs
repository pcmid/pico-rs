use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::ProtocolError;

use super::presets::{
    AudioOutputMode, COLOR_MODE_NONE_LINKED_UI_GAMMA, ColorMode, FaceTrackingPreset,
    MAX_AUDIO_MIC_VOLUME_PCT, OpenXrRuntimeChoice, VstChromaKey, clamp_audio_mic_volume_pct,
    clamp_desktop_mipmap_bias, controller_sensitivity_ui_to_wire,
    controller_sensitivity_wire_to_ui, gamma_ui_to_wire, gamma_wire_to_ui, sharpen_ui_pct_to_wire,
    sharpen_wire_to_ui_pct,
};
use super::{expect_bool, expect_f64, expect_object, format_clean_number};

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
