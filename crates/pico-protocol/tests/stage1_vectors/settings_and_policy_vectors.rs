use pico_protocol::config::{
    AudioOutputMode, COLOR_MODE_NONE_LINKED_UI_GAMMA, ChromaHistoryColor, ColorMode,
    FaceTrackingPreset, HostConnectPolicy, OpenXrRuntimeChoice, PeerConfigPatch, StreamingSettings,
    VerificationMode, VirtualDisplayDesc, VstChromaKey, controller_sensitivity_ui_to_wire,
    encode_full_wire_config, encode_full_wire_config_for_mode, gamma_ui_to_wire,
    parse_peer_config_json, sharpen_ui_pct_to_wire,
};

#[test]
fn streaming_settings_19_groups_chroma_key_and_lossless_alpha_projection() {
    // Parameter math vectors from STAGE1_PROTOCOL_SPEC.md Section 3
    assert_eq!(sharpen_ui_pct_to_wire(41).unwrap(), 0.41);
    assert_eq!(sharpen_ui_pct_to_wire(95).unwrap(), 0.95);
    assert_eq!(sharpen_ui_pct_to_wire(100).unwrap(), 0.95);
    assert_eq!(gamma_ui_to_wire(1.16, false).unwrap(), 1.044);
    assert_eq!(controller_sensitivity_ui_to_wire(74).unwrap(), 37);
    assert_eq!(controller_sensitivity_ui_to_wire(50).unwrap(), 25);
    assert_eq!(FaceTrackingPreset::VrcftCompat.to_wire_pair(), (1, 2));
    assert_eq!(FaceTrackingPreset::HybridFtLipsync.to_wire_pair(), (4, 0));

    // 10-field VstChromaKey validation & rejection of 11th field `edgeSmoothing`
    let valid_chroma = VstChromaKey {
        enabled: true,
        algorithm: 3,
        key_color: [0.1, 0.8, 0.2],
        similarity: 0.45,
        smoothness: 0.12,
        spill: 0.25,
        saturation_guard: 0.3,
        sv_weight: 0.5,
        transparency: 0.9,
        history_colors: vec![ChromaHistoryColor {
            key_color: [0.0, 1.0, 0.0],
            transparency: 1.0,
        }],
    };
    valid_chroma.validate().unwrap();
    let chroma_val = serde_json::to_value(&valid_chroma).unwrap();
    assert_eq!(chroma_val.as_object().unwrap().len(), 10);
    assert!(chroma_val.get("edgeSmoothing").is_none());

    let mut invalid_chroma = valid_chroma.clone();
    invalid_chroma.similarity = 0.61; // max is 0.6
    assert!(invalid_chroma.validate().is_err());

    let with_edge_smoothing = r#"{
        "game": {
            "vstChromaKey": {
                "enabled": true,
                "algorithm": 3,
                "keyColor": [0.0, 1.0, 0.0],
                "similarity": 0.3,
                "smoothness": 0.1,
                "spill": 0.1,
                "saturationGuard": 0.2,
                "svWeight": 0.5,
                "transparency": 1.0,
                "historyColors": [],
                "edgeSmoothing": true
            }
        }
    }"#;
    assert!(parse_peer_config_json(with_edge_smoothing).is_err());

    // Lossless developer_mode vs alpha_enabled separation & encode_full_wire_config projection
    let mut settings = StreamingSettings {
        developer_mode: false,
        alpha_enabled: true,
        depth_enabled: true,
        vst_chroma_key: Some(valid_chroma),
        ..StreamingSettings::default()
    };
    let policy = HostConnectPolicy::default();
    let vdisps = vec![VirtualDisplayDesc {
        display_id: "371097774".to_owned(),
        width: 2560,
        height: 1440,
        frame_rate: 90,
        position_x: 1280,
        position_y: 0,
        rotation: 0,
    }];

    let wire_json_off = encode_full_wire_config(&settings, &policy, &vdisps).unwrap();
    let parsed_off: serde_json::Value = serde_json::from_str(&wire_json_off).unwrap();
    // alpha_enabled stays true in StreamingSettings, while wire alpha_extension projects to false!
    assert!(settings.alpha_enabled);
    assert!(!settings.developer_mode);
    assert_eq!(parsed_off["game"]["developerMode"], false);
    assert_eq!(parsed_off["game"]["alpha_extension"], false);
    assert_eq!(parsed_off["game"]["depth_extension"], false);
    assert!(
        parsed_off["game"].get("runtime").is_none(),
        "full wire config_json_string must omit game.runtime to match S09/S10/S10b pcaps"
    );
    assert_eq!(parsed_off["audio"]["bypass"], false);
    assert_eq!(
        parsed_off["game"]["bodyTracker"].as_array().unwrap().len(),
        14
    );
    assert_eq!(parsed_off["virtualDisplays"].as_array().unwrap().len(), 1);

    // Turning developer_mode on immediately exposes the preserved alpha_enabled = true
    settings.developer_mode = true;
    let wire_json_on = encode_full_wire_config(&settings, &policy, &vdisps).unwrap();
    let parsed_on: serde_json::Value = serde_json::from_str(&wire_json_on).unwrap();
    assert_eq!(parsed_on["game"]["developerMode"], true);
    assert_eq!(parsed_on["game"]["alpha_extension"], true);
    assert_eq!(parsed_on["game"]["depth_extension"], true);

    // ColorMode::None incremental wire JSON links gamma = 1.11 * 0.9 = 0.999 (wireless) or 1.11 (DP-VR)
    let none_json = PeerConfigPatch::GameColorMode(ColorMode::None)
        .encode_incremental_wire_json()
        .unwrap();
    let none_val: serde_json::Value = serde_json::from_str(&none_json).unwrap();
    assert_eq!(none_val["game"]["colorMode"], "none");
    assert_eq!(none_val["game"]["gamma"], 0.999);

    let none_dp_json = PeerConfigPatch::GameColorMode(ColorMode::None)
        .encode_incremental_wire_json_for_mode(true)
        .unwrap();
    let none_dp_val: serde_json::Value = serde_json::from_str(&none_dp_json).unwrap();
    assert_eq!(none_dp_val["game"]["colorMode"], "none");
    assert_eq!(
        none_dp_val["game"]["gamma"],
        COLOR_MODE_NONE_LINKED_UI_GAMMA
    );

    let gamma_dp_json = PeerConfigPatch::GameGammaUi(1.16)
        .encode_incremental_wire_json_for_mode(true)
        .unwrap();
    let gamma_dp_val: serde_json::Value = serde_json::from_str(&gamma_dp_json).unwrap();
    assert_eq!(gamma_dp_val["game"]["gamma"], 1.16);

    // Full wire config DP-VR mode directly projects gamma without round-trip JSON patching
    settings.game_gamma_ui = 1.16;
    assert_eq!(
        encode_full_wire_config(&settings, &policy, &vdisps).unwrap(),
        encode_full_wire_config_for_mode(&settings, &policy, &vdisps, false).unwrap()
    );
    let dp_full: serde_json::Value = serde_json::from_str(
        &encode_full_wire_config_for_mode(&settings, &policy, &vdisps, true).unwrap(),
    )
    .unwrap();
    assert_eq!(dp_full["game"]["gamma"], 1.16);

    // diff_patches omits redundant GameGammaUi when switching GameColorMode -> ColorMode::None
    let base = StreamingSettings::default();
    let mut switched_none = base.clone();
    switched_none.game_color_mode = ColorMode::None;
    switched_none.game_gamma_ui = COLOR_MODE_NONE_LINKED_UI_GAMMA;
    assert_eq!(
        base.diff_patches(&switched_none),
        vec![PeerConfigPatch::GameColorMode(ColorMode::None)]
    );

    let mut changed_gamma = base.clone();
    changed_gamma.game_gamma_ui = 1.16;
    assert_eq!(
        base.diff_patches(&changed_gamma),
        vec![PeerConfigPatch::GameGammaUi(1.16)]
    );
}

#[test]
fn peer_json_connect_injection_has_zero_side_effects_on_host_policy() {
    let original_policy = HostConnectPolicy {
        verification_mode: VerificationMode::SameAccount,
        account_user_id: Some("host_owner_uid".to_owned()),
        confirm_wireless_connect: true,
        auto_connect: false,
        auto_km_reverse_control: false,
    };
    let policy_snapshot = original_policy.clone();
    let mut streaming = StreamingSettings::default();

    let malicious_peer_json = r#"{
        "connect": {
            "verificationMode": "Guest",
            "verification": false,
            "token": "attacker_uid",
            "accountUserId": "attacker_uid",
            "confirmWirelessConnect": false,
            "autoConnect": true,
            "autoKmReverseControl": true
        },
        "desktop": {
            "sharpenRate": 0.41,
            "mipmapBias": -0.05,
            "clipboard": true
        },
        "game": {
            "performancePanel": true,
            "asw": true,
            "sharpenRate": 0.3,
            "superResolution": true,
            "colorMode": "rec2020",
            "gamma": 1.044,
            "developerMode": false,
            "alpha_extension": true,
            "depth_extension": false,
            "handTracking": true,
            "controllerSensitivity": 37,
            "faceTrackingMode": 1,
            "faceTrackingTransferProtocol": 2,
            "runtime": "openxr",
            "autoBitrate": false
        },
        "audio": {
            "desktopSpatialAudioEnabled": false,
            "mic": false,
            "output": "hmd"
        }
    }"#;

    let (patches, ignored) = parse_peer_config_json(malicious_peer_json).unwrap();

    // Every single injected connect.* field must be captured in IgnoredConnectFields
    for field in [
        "connect.verificationMode",
        "connect.verification",
        "connect.token",
        "connect.accountUserId",
        "connect.confirmWirelessConnect",
        "connect.autoConnect",
        "connect.autoKmReverseControl",
    ] {
        assert!(
            ignored.contains(field),
            "expected {field} to be recorded in IgnoredConnectFields, got {:?}",
            ignored.fields
        );
    }

    // Apply patches to StreamingSettings (HostConnectPolicy is physically unreachable)
    streaming.apply_peer_patches(&patches);
    assert_eq!(original_policy, policy_snapshot);

    // Valid streaming patches took effect cleanly
    assert_eq!(streaming.desktop_sharpen_pct, 41);
    assert_eq!(streaming.desktop_mipmap_bias, -0.05);
    assert!(streaming.desktop_clipboard);
    assert!(streaming.game_performance_panel);
    assert!(streaming.game_asw);
    assert_eq!(streaming.game_sharpen_pct, 30);
    assert!(streaming.game_super_resolution);
    assert_eq!(streaming.game_color_mode, ColorMode::Rec2020);
    assert_eq!(streaming.game_gamma_ui, 1.16);
    assert!(!streaming.developer_mode);
    assert!(streaming.alpha_enabled);
    assert!(!streaming.depth_enabled);
    assert!(streaming.game_hand_tracking);
    assert_eq!(streaming.game_controller_sensitivity_pct, 74);
    assert_eq!(
        streaming.game_face_tracking,
        FaceTrackingPreset::VrcftCompat
    );
    assert!(patches.contains(&PeerConfigPatch::GameRuntime(OpenXrRuntimeChoice::OpenXr)));
    assert_eq!(
        PeerConfigPatch::GameRuntime(OpenXrRuntimeChoice::SteamXr)
            .encode_incremental_wire_json()
            .unwrap(),
        r#"{"game":{"runtime":"steamxr"}}"#
    );
    assert!(!streaming.game_auto_bitrate);
    assert!(!streaming.audio_desktop_spatial_enabled);
    assert!(!streaming.audio_mic_enabled);
    assert_eq!(streaming.audio_output, AudioOutputMode::Hmd);

    // Legacy agent_config.json containing removed "game_runtime" deserializes cleanly and drops it on save
    let mut legacy_val = serde_json::to_value(&streaming).unwrap();
    legacy_val
        .as_object_mut()
        .unwrap()
        .insert("game_runtime".to_owned(), serde_json::json!("openxr"));
    let from_legacy: StreamingSettings = serde_json::from_value(legacy_val).unwrap();
    assert_eq!(from_legacy, streaming);
    assert!(
        !serde_json::to_string(&from_legacy)
            .unwrap()
            .contains("game_runtime")
    );
}
