use pico_protocol::config::StreamingSettings;
use pico_protocol::media::{encode_audio_session_config_json, encode_auto_rate_panel_json};
use pico_protocol::messages::{
    MOTION_ACTION_HOVER_MOVE, MotionEvent, MouseCursorStyleEvent, XrShellInputButtonEvent,
};
use prost::Message;

#[test]
fn audio_mic_volume_defaults_legacy_deserialization_clamping_and_autoratepanel_wire_json() {
    use pico_protocol::config::{
        DEFAULT_AUDIO_MIC_VOLUME_PCT, MAX_AUDIO_MIC_VOLUME_PCT, PeerConfigPatch,
        clamp_audio_mic_volume_pct, parse_peer_config_json,
    };

    // 1) 默认值 50 与重置联动
    let mut settings = StreamingSettings::default();
    assert_eq!(settings.audio_mic_volume_pct, DEFAULT_AUDIO_MIC_VOLUME_PCT);
    assert_eq!(settings.audio_mic_volume_pct, 50);
    assert!(settings.is_audio_default());
    assert_eq!(
        settings.set_audio_mic_volume_pct(180),
        MAX_AUDIO_MIC_VOLUME_PCT
    );
    assert_eq!(settings.audio_mic_volume_pct, 100);
    assert!(!settings.is_audio_default());
    settings.reset_audio_defaults();
    assert_eq!(settings.audio_mic_volume_pct, 50);
    assert!(settings.is_audio_default());

    // 2) 缺少 audio_mic_volume_pct 的旧配置 JSON 向后兼容反序列化为默认值 50
    let mut raw_val = serde_json::to_value(&settings).unwrap();
    raw_val
        .as_object_mut()
        .unwrap()
        .remove("audio_mic_volume_pct");
    let legacy: StreamingSettings = serde_json::from_value(raw_val.clone()).unwrap();
    assert_eq!(legacy.audio_mic_volume_pct, 50);
    legacy.validate().unwrap();

    // 3) 越界输入值在反序列化与钳制函数中被安全收束至 0..=100
    raw_val
        .as_object_mut()
        .unwrap()
        .insert("audio_mic_volume_pct".to_owned(), serde_json::json!(250));
    let clamped_high: StreamingSettings = serde_json::from_value(raw_val.clone()).unwrap();
    assert_eq!(clamped_high.audio_mic_volume_pct, 100);
    raw_val
        .as_object_mut()
        .unwrap()
        .insert("audio_mic_volume_pct".to_owned(), serde_json::json!(-12));
    let clamped_low: StreamingSettings = serde_json::from_value(raw_val).unwrap();
    assert_eq!(clamped_low.audio_mic_volume_pct, 0);
    assert_eq!(clamp_audio_mic_volume_pct(255), 100);

    // 手动构造越界值必须被 validate() 拦截
    let invalid = StreamingSettings {
        audio_mic_volume_pct: 120,
        ..StreamingSettings::default()
    };
    assert!(invalid.validate().is_err());

    // 4) 会话音频配置 JSON 与增量补丁精确写入 micVolume
    settings.set_audio_mic_volume_pct(78);
    let audio_cfg: serde_json::Value =
        serde_json::from_str(&encode_audio_session_config_json(&settings).unwrap()).unwrap();
    assert_eq!(audio_cfg["micVolume"], 78);

    let (patches, _) = parse_peer_config_json(r#"{"audio":{"micVolume":135}}"#).unwrap();
    assert_eq!(patches, vec![PeerConfigPatch::AudioMicVolumePct(100)]);
    settings.apply_peer_patches(&patches);
    assert_eq!(settings.audio_mic_volume_pct, 100);
    let inc: serde_json::Value = serde_json::from_str(
        &PeerConfigPatch::AudioMicVolumePct(140)
            .encode_incremental_wire_json()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inc["audio"]["micVolume"], 100);

    // 5) autoRatePanel 激活态 JSON 精确字段名（active / qosRatio / targetKbps）
    let active_panel: serde_json::Value =
        serde_json::from_str(&encode_auto_rate_panel_json(true, 0.725, 43_500)).unwrap();
    assert_eq!(active_panel["autoRatePanel"]["active"], true);
    assert_eq!(active_panel["autoRatePanel"]["targetKbps"], 43_500);
    assert!((active_panel["autoRatePanel"]["qosRatio"].as_f64().unwrap() - 0.725).abs() < 1e-12);
}

#[test]
fn input_device_types_keycode_maps_and_cursor_styles_roundtrip() {
    use pico_protocol::input::{
        PICO_WHEEL_UNITS_PER_DETENT, android_keycode_to_evdev, apple_carbon_to_evdev, evdev,
        evdev_mouse_button_to_pico, input_device_key_to_evdev, pico_mouse_button_to_evdev,
        windows_vk_to_evdev,
    };
    use pico_protocol::messages::{
        HMD_MOUSE_SCROLL_KEYCODE, InputDeviceEvent, InputDeviceType, MOTION_ACTION_DOWN,
        MOTION_ACTION_SCROLL, MOTION_AXIS_VSCROLL, MOUSE_BTN_EXTRA, MOUSE_BTN_LEFT,
        MOUSE_BTN_MIDDLE, MOUSE_BTN_RIGHT, MOUSE_BTN_SIDE, MOUSE_MOVE_KEYCODE, MOUSE_WHEEL_KEYCODE,
        MouseCursorStyle, PCH_MOUSE_BTN_BACK, PCH_MOUSE_BTN_FORWARD, PCH_MOUSE_BTN_LEFT,
        PCH_MOUSE_BTN_MIDDLE, PCH_MOUSE_BTN_RIGHT, PchRequestEvent,
        XR_SHELL_SOURCE_CONTROLLER_BUTTON, XR_SHELL_SOURCE_DISPLAY_REGION,
    };

    // 1) All 6 InputDeviceType values round-trip cleanly
    for (raw, expected) in [
        (0, InputDeviceType::KeyboardReset),
        (1, InputDeviceType::Mouse),
        (2, InputDeviceType::KeyboardApple),
        (3, InputDeviceType::KeyboardWindows),
        (4, InputDeviceType::KeyboardUInput),
        (5, InputDeviceType::KeyboardAndroid),
    ] {
        assert_eq!(InputDeviceType::from_i32(raw), Some(expected));
        assert_eq!(expected.as_i32(), raw);
    }
    assert_eq!(InputDeviceType::from_i32(99), None);

    // 2) Exact 36B S09 MotionEvent wire length when axis fields are zero, plus scroll fields
    let hover_ev = MotionEvent {
        hmd_timestamp_ms: 106_388_861,
        display_id: "359063537".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_HOVER_MOVE,
        norm_x: 0.5,
        norm_y: 0.25,
        axis_type: 0,
        axis_value: 0,
    };
    assert_eq!(hover_ev.encode_to_vec().len(), 36);
    let scroll_ev = MotionEvent {
        hmd_timestamp_ms: 106_388_900,
        display_id: "359063537".to_owned(),
        source_or_tool_type: 7,
        action: MOTION_ACTION_SCROLL,
        norm_x: 0.5,
        norm_y: 0.5,
        axis_type: MOTION_AXIS_VSCROLL,
        axis_value: -120,
    };
    let decoded_scroll = MotionEvent::decode(scroll_ev.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded_scroll, scroll_ev);
    assert_eq!(MOTION_ACTION_DOWN, 0);

    // 3) XRShellInputButtonEvent S09 wire truth vectors:
    //    - entering display region: c8 0c 63 d8 0c 01 (source_type=99, active=true)
    //    - leaving display region:  c8 0c 63          (source_type=99, active=false)
    //    - controller button source: a8 06 b6 92 ef 4f c8 0c 02 d0 0c 94 4e
    let region_enter = XrShellInputButtonEvent {
        sample_time_ms: 0,
        source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
        button_id: 0,
        active: true,
    };
    let region_leave = XrShellInputButtonEvent {
        sample_time_ms: 0,
        source_type: XR_SHELL_SOURCE_DISPLAY_REGION,
        button_id: 0,
        active: false,
    };
    let controller_src = XrShellInputButtonEvent {
        sample_time_ms: 167_495_990,
        source_type: XR_SHELL_SOURCE_CONTROLLER_BUTTON,
        button_id: 10_004,
        active: false,
    };
    assert_eq!(
        region_enter.encode_to_vec(),
        vec![0xc8, 0x0c, 0x63, 0xd8, 0x0c, 0x01]
    );
    assert_eq!(region_leave.encode_to_vec(), vec![0xc8, 0x0c, 0x63]);
    assert_eq!(
        controller_src.encode_to_vec(),
        vec![
            0xa8, 0x06, 0xb6, 0x92, 0xef, 0x4f, 0xc8, 0x0c, 0x02, 0xd0, 0x0c, 0x94, 0x4e
        ]
    );
    assert_eq!(
        XrShellInputButtonEvent::decode(region_enter.encode_to_vec().as_slice()).unwrap(),
        region_enter
    );
    assert_eq!(
        XrShellInputButtonEvent::decode(region_leave.encode_to_vec().as_slice()).unwrap(),
        region_leave
    );
    assert_eq!(
        XrShellInputButtonEvent::decode(controller_src.encode_to_vec().as_slice()).unwrap(),
        controller_src
    );

    // 3b) PCHRequestEvent exact wire encoding (tag 1: u64, tag 2: f32, tag 3: f32, tag 4: bool)
    let pch_enter = PchRequestEvent::enter(359_063_537, 1.0, 0.5);
    let pch_enter_raw = pch_enter.encode_to_vec();
    let mut expected_pch_enter = vec![0x08, 0xf1, 0xbf, 0x9b, 0xab, 0x01]; // tag 1 varint 359063537
    expected_pch_enter.push(0x15); // tag 2 fixed32
    expected_pch_enter.extend_from_slice(&1.0_f32.to_le_bytes());
    expected_pch_enter.push(0x1d); // tag 3 fixed32
    expected_pch_enter.extend_from_slice(&0.5_f32.to_le_bytes());
    expected_pch_enter.extend_from_slice(&[0x20, 0x01]); // tag 4 bool true
    assert_eq!(pch_enter_raw, expected_pch_enter);
    assert_eq!(
        PchRequestEvent::decode(pch_enter_raw.as_slice()).unwrap(),
        pch_enter
    );
    let pch_cancel = PchRequestEvent::cancel();
    assert!(pch_cancel.encode_to_vec().is_empty());
    assert_eq!(PchRequestEvent::decode(&[][..]).unwrap(), pch_cancel);

    // 4) Bidirectional InputDeviceEvent constructors preserve exact wire semantics
    assert_eq!(
        InputDeviceEvent::keyboard_reset().encode_to_vec(),
        vec![0x22, 0x00, 0x2a, 0x00]
    );
    let uinput_a = InputDeviceEvent::keyboard_uinput(evdev::KEY_A, true);
    assert_eq!(
        uinput_a.device_type_enum(),
        Some(InputDeviceType::KeyboardUInput)
    );
    assert_eq!(
        InputDeviceEvent::decode(uinput_a.encode_to_vec().as_slice()).unwrap(),
        uinput_a
    );
    let move_ev = InputDeviceEvent::mouse_move_relative(4.0, -2.0);
    assert_eq!(move_ev.keycode, MOUSE_MOVE_KEYCODE);
    assert_eq!(
        InputDeviceEvent::decode(move_ev.encode_to_vec().as_slice()).unwrap(),
        move_ev
    );
    let scroll_in = InputDeviceEvent::mouse_scroll(0.0, -PICO_WHEEL_UNITS_PER_DETENT);
    assert_eq!(scroll_in.keycode, MOUSE_WHEEL_KEYCODE);
    assert!((PICO_WHEEL_UNITS_PER_DETENT - 20.0).abs() < f32::EPSILON);
    assert_eq!(
        InputDeviceEvent::decode(scroll_in.encode_to_vec().as_slice()).unwrap(),
        scroll_in
    );
    let hmd_wheel = InputDeviceEvent::hmd_mouse_scroll(0.5, 0.25, 0.0, -1.0);
    assert_eq!(hmd_wheel.keycode, HMD_MOUSE_SCROLL_KEYCODE);
    assert!(!hmd_wheel.down);
    assert_eq!(hmd_wheel.relative.unwrap().z, 0.0);
    assert_eq!(
        InputDeviceEvent::decode(hmd_wheel.encode_to_vec().as_slice()).unwrap(),
        hmd_wheel
    );
    let hmd_touchpad = InputDeviceEvent::hmd_touchpad_scroll(0.5, 0.25, 30.0, -60.0);
    assert_eq!(hmd_touchpad.keycode, HMD_MOUSE_SCROLL_KEYCODE);
    assert!(!hmd_touchpad.down);
    assert_eq!(hmd_touchpad.relative.unwrap().z, 1.0);
    let hmd_touchpad_raw = hmd_touchpad.encode_to_vec();
    assert_eq!(
        InputDeviceEvent::decode(hmd_touchpad_raw.as_slice()).unwrap(),
        hmd_touchpad
    );
    assert_eq!(
        hmd_touchpad_raw.len(),
        hmd_wheel.encode_to_vec().len() + 5 + 5,
        "z=1.0 adds 5B tag+float in relative and non-zero x adds 5B in absolute"
    );
    // HMD -> PC left button (keycode = 1): 08 01 10 01 18 01
    let hmd_left_btn = InputDeviceEvent::mouse_button(MOUSE_BTN_LEFT, true);
    assert_eq!(
        hmd_left_btn.encode_to_vec(),
        vec![0x08, 0x01, 0x10, 0x01, 0x18, 0x01]
    );
    // PC -> HMD left button (keycode = 0 omitted in proto3): press 08 01 18 01, release 08 01
    let pch_left_down = InputDeviceEvent::mouse_button_evdev(evdev::BTN_LEFT, true).unwrap();
    assert_eq!(pch_left_down.keycode, PCH_MOUSE_BTN_LEFT);
    assert_eq!(pch_left_down.encode_to_vec(), vec![0x08, 0x01, 0x18, 0x01]);
    assert_eq!(
        InputDeviceEvent::decode(pch_left_down.encode_to_vec().as_slice()).unwrap(),
        pch_left_down
    );
    let pch_left_up = InputDeviceEvent::mouse_button_evdev(evdev::BTN_LEFT, false).unwrap();
    assert_eq!(pch_left_up.keycode, PCH_MOUSE_BTN_LEFT);
    assert_eq!(pch_left_up.encode_to_vec(), vec![0x08, 0x01]);
    assert_eq!(
        InputDeviceEvent::decode(pch_left_up.encode_to_vec().as_slice()).unwrap(),
        pch_left_up
    );

    // 5) Asymmetric mouse button maps: HMD -> PC (Android bitmask 1/2/4/8/16) vs PC -> HMD (0..=4: 3=Back, 4=Forward)
    assert_eq!(PCH_MOUSE_BTN_BACK, 3);
    assert_eq!(PCH_MOUSE_BTN_FORWARD, 4);
    assert_eq!(pico_mouse_button_to_evdev(0), None);
    assert_eq!(pico_mouse_button_to_evdev(3), None);
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_LEFT),
        Some(evdev::BTN_LEFT)
    );
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_RIGHT),
        Some(evdev::BTN_RIGHT)
    );
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_MIDDLE),
        Some(evdev::BTN_MIDDLE)
    );
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_SIDE),
        Some(evdev::BTN_SIDE)
    );
    assert_eq!(
        pico_mouse_button_to_evdev(MOUSE_BTN_EXTRA),
        Some(evdev::BTN_EXTRA)
    );
    assert_eq!(pico_mouse_button_to_evdev(MOUSE_MOVE_KEYCODE), None);
    assert_eq!(pico_mouse_button_to_evdev(MOUSE_WHEEL_KEYCODE), None);
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_LEFT),
        Some(PCH_MOUSE_BTN_LEFT)
    );
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_RIGHT),
        Some(PCH_MOUSE_BTN_RIGHT)
    );
    assert_eq!(
        evdev_mouse_button_to_pico(evdev::BTN_MIDDLE),
        Some(PCH_MOUSE_BTN_MIDDLE)
    );
    assert_eq!(evdev_mouse_button_to_pico(evdev::BTN_SIDE), Some(3));
    assert_eq!(evdev_mouse_button_to_pico(evdev::BTN_BACK), Some(3));
    assert_eq!(evdev_mouse_button_to_pico(evdev::BTN_EXTRA), Some(4));
    assert_eq!(evdev_mouse_button_to_pico(evdev::BTN_FORWARD), Some(4));

    // 6) Stateless keyboard keycode mapping across all 4 source schemes -> Linux evdev
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardUInput, i32::from(evdev::KEY_K)),
        Some(evdev::KEY_K)
    );
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardUInput, 0),
        None
    );
    assert_eq!(windows_vk_to_evdev(0x41), Some(evdev::KEY_A));
    assert_eq!(windows_vk_to_evdev(0x5A), Some(evdev::KEY_Z));
    assert_eq!(windows_vk_to_evdev(0x0D), Some(evdev::KEY_ENTER));
    assert_eq!(windows_vk_to_evdev(0xA0), Some(evdev::KEY_LEFTSHIFT));
    assert_eq!(windows_vk_to_evdev(0xA3), Some(evdev::KEY_RIGHTCTRL));
    assert_eq!(windows_vk_to_evdev(0xA6), Some(evdev::KEY_BACK));
    assert_eq!(windows_vk_to_evdev(0xA7), Some(evdev::KEY_FORWARD));
    assert_eq!(windows_vk_to_evdev(0x7B), Some(evdev::KEY_F12));
    assert_eq!(apple_carbon_to_evdev(0x00), Some(evdev::KEY_A));
    assert_eq!(apple_carbon_to_evdev(0x24), Some(evdev::KEY_ENTER));
    assert_eq!(apple_carbon_to_evdev(0x35), Some(evdev::KEY_ESC));
    assert_eq!(apple_carbon_to_evdev(0x37), Some(evdev::KEY_LEFTMETA));
    assert_eq!(apple_carbon_to_evdev(0x7B), Some(evdev::KEY_LEFT));
    assert_eq!(android_keycode_to_evdev(4), Some(evdev::KEY_BACK));
    assert_eq!(android_keycode_to_evdev(29), Some(evdev::KEY_A));
    assert_eq!(android_keycode_to_evdev(54), Some(evdev::KEY_Z));
    assert_eq!(android_keycode_to_evdev(66), Some(evdev::KEY_ENTER));
    assert_eq!(android_keycode_to_evdev(67), Some(evdev::KEY_BACKSPACE));
    assert_eq!(android_keycode_to_evdev(111), Some(evdev::KEY_ESC));
    assert_eq!(android_keycode_to_evdev(113), Some(evdev::KEY_LEFTCTRL));
    assert_eq!(android_keycode_to_evdev(125), Some(evdev::KEY_FORWARD));
    assert_eq!(android_keycode_to_evdev(131), Some(evdev::KEY_F1));
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardWindows, 0x4B),
        Some(evdev::KEY_K)
    );
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardApple, 0x28),
        Some(evdev::KEY_K)
    );
    assert_eq!(
        input_device_key_to_evdev(InputDeviceType::KeyboardAndroid, 39),
        Some(evdev::KEY_K)
    );
    assert_eq!(input_device_key_to_evdev(InputDeviceType::Mouse, 1), None);

    // 7) MouseCursorStyleEvent 0..=11 exact wire encoding (0 => 0 bytes, 1..=11 => [0x08, v])
    for style in MouseCursorStyle::ALL {
        let ev = MouseCursorStyleEvent::from_style(style);
        assert_eq!(ev.style(), Some(style));
        let encoded = ev.encode_to_vec();
        if style == MouseCursorStyle::Unknown {
            assert!(encoded.is_empty());
        } else {
            assert_eq!(encoded, vec![0x08, style.as_i32() as u8]);
        }
        let decoded = MouseCursorStyleEvent::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.style(), Some(style));
    }
    assert_eq!(MouseCursorStyle::from_i32(12), None);

    // 8) Legacy StreamingSettings JSON containing removed non-native fields deserializes cleanly
    //    and re-serialization MUST NOT emit those removed keys.
    let mut val = serde_json::to_value(StreamingSettings::default()).unwrap();
    val.as_object_mut().unwrap().insert(
        "desktop_remote_input".to_owned(),
        serde_json::Value::Bool(false),
    );
    val.as_object_mut().unwrap().insert(
        "host_input_capture_enabled".to_owned(),
        serde_json::Value::Bool(false),
    );
    val.as_object_mut().unwrap().insert(
        "host_input_trigger_edge".to_owned(),
        serde_json::Value::String("manual_only".to_owned()),
    );
    let parsed: StreamingSettings = serde_json::from_value(val).unwrap();
    assert_eq!(parsed, StreamingSettings::default());
    let reserialized = serde_json::to_string(&parsed).unwrap();
    assert!(!reserialized.contains("desktop_remote_input"));
    assert!(!reserialized.contains("host_input_capture_enabled"));
    assert!(!reserialized.contains("host_input_trigger_edge"));
}

#[test]
fn stage_b_pch_input_scroll_buttons_and_native_wire_config() {
    use pico_protocol::config::{
        HostConnectPolicy, encode_connect_policy_change_json, encode_full_wire_config,
    };
    use pico_protocol::input::{
        PCH_MOUSE_BTN_BACK, PCH_MOUSE_BTN_FORWARD, PCH_MOUSE_BTN_LEFT, PCH_MOUSE_BTN_MIDDLE,
        PCH_MOUSE_BTN_RIGHT, evdev,
    };
    use pico_protocol::messages::{InputDeviceEvent, PchRequestEvent};

    // 1) PC -> HMD (0-based) evdev mouse button mapping including BTN_BACK (3) / BTN_FORWARD (4)
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_LEFT, true),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_LEFT, true))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_RIGHT, false),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_RIGHT, false))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_MIDDLE, true),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_MIDDLE, true))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_SIDE, true),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_BACK, true))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_BACK, true),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_BACK, true))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_EXTRA, false),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_FORWARD, false))
    );
    assert_eq!(
        InputDeviceEvent::mouse_button_evdev(evdev::BTN_FORWARD, false),
        Some(InputDeviceEvent::mouse_button(PCH_MOUSE_BTN_FORWARD, false))
    );
    assert_eq!(InputDeviceEvent::mouse_button_evdev(0xFFFF, true), None);

    // 2) Scroll 13B exact Stage 1/2 wire match with official 20.0 units/detent
    let scroll_v = InputDeviceEvent::mouse_scroll(0.0, 20.0);
    assert_eq!(scroll_v.encode_to_vec().len(), 13);

    // 3) PchRequestEvent::exit / enter enforce non-zero cursor_screen_object_id and clamped coords
    let exit_ev = PchRequestEvent::exit(359_063_537, 0.25, 0.75);
    assert_eq!(exit_ev.cursor_screen_object_id, 359_063_537);
    assert!(!exit_ev.active);
    assert!((exit_ev.mouse_position_x - 0.25).abs() < 1e-6);
    assert!((exit_ev.mouse_position_y - 0.75).abs() < 1e-6);
    let exit_decoded = PchRequestEvent::decode(exit_ev.encode_to_vec().as_slice()).unwrap();
    assert_eq!(exit_decoded, exit_ev);

    let exit_zero_guard = PchRequestEvent::exit(0, -0.5, 1.5);
    assert_eq!(exit_zero_guard.cursor_screen_object_id, 1);
    assert!(!exit_zero_guard.active);
    assert_eq!(exit_zero_guard.mouse_position_x, 0.0);
    assert_eq!(exit_zero_guard.mouse_position_y, 1.0);

    let enter_zero_guard = PchRequestEvent::enter(0, f32::NAN, f32::INFINITY);
    assert_eq!(enter_zero_guard.cursor_screen_object_id, 1);
    assert!(enter_zero_guard.active);
    assert_eq!(enter_zero_guard.mouse_position_x, 0.5);
    assert_eq!(enter_zero_guard.mouse_position_y, 0.5);

    // 4) Native wire JSON contains connect.autoKmReverseControl and zero removed custom keys
    let settings = StreamingSettings::default();
    let policy = HostConnectPolicy {
        auto_km_reverse_control: true,
        ..HostConnectPolicy::default()
    };
    let wire_json = encode_full_wire_config(&settings, &policy, &[]).unwrap();
    assert!(!wire_json.contains("desktop_remote_input"));
    assert!(!wire_json.contains("host_input_capture_enabled"));
    assert!(!wire_json.contains("host_input_trigger_edge"));
    assert!(!wire_json.contains("hostInputCapture"));
    assert!(wire_json.contains("\"autoKmReverseControl\":true"));

    let connect_change = encode_connect_policy_change_json(&policy).unwrap();
    let parsed_change: serde_json::Value = serde_json::from_str(&connect_change).unwrap();
    assert_eq!(
        parsed_change["connect"]["autoKmReverseControl"],
        serde_json::Value::Bool(true)
    );
}
