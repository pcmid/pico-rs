use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::ProtocolError;

use super::format_wire_number;
use super::presets::{
    clamp_audio_mic_volume_pct, clamp_desktop_mipmap_bias, controller_sensitivity_ui_to_wire,
    gamma_ui_to_wire, sharpen_ui_pct_to_wire,
};
use super::settings::{HostConnectPolicy, StreamingSettings, VerificationMode};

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
