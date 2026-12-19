mod peer_patch;
mod presets;
mod settings;
mod wire_encode;

use serde_json::{Map, Value, json};

use crate::error::ProtocolError;

pub use self::peer_patch::{IgnoredConnectFields, PeerConfigPatch, parse_peer_config_json};
pub use self::presets::{
    AudioOutputMode, COLOR_MODE_NONE_LINKED_UI_GAMMA, ChromaHistoryColor, ColorMode,
    DEFAULT_AUDIO_MIC_VOLUME_PCT, FaceTrackingPreset, MAX_AUDIO_MIC_VOLUME_PCT,
    MAX_VR_BITRATE_AVC_HIGH_MBPS, MAX_VR_BITRATE_STANDARD_MBPS, MIN_VR_BITRATE_MBPS,
    OpenXrRuntimeChoice, VrBitrateByPreset, VrCodecPreference, VrResolutionPreset, VstChromaKey,
    clamp_audio_mic_volume_pct, clamp_desktop_mipmap_bias, clamp_vr_bitrate_mbps,
    controller_sensitivity_ui_to_wire, controller_sensitivity_wire_to_ui, gamma_ui_to_wire,
    gamma_wire_to_ui, max_vr_bitrate_mbps, sharpen_ui_pct_to_wire, sharpen_wire_to_ui_pct,
    validate_audio_mic_volume_pct, validate_vr_bitrate_mbps,
};
pub use self::settings::{HostConnectPolicy, StreamingSettings, VerificationMode};
pub use self::wire_encode::{
    BodyTrackerJointEntry, VirtualDisplayDesc, default_body_tracker_joints,
    encode_connect_policy_change_json, encode_full_wire_config, encode_full_wire_config_for_mode,
};
pub(crate) use self::wire_encode::{
    build_base_audio_wire_map, build_base_desktop_wire_map, build_base_game_wire_map,
};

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
