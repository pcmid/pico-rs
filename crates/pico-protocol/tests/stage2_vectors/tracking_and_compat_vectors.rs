use pico_protocol::frame::{encode_mux_frame_bytes, try_decode_mux_frame};
use pico_protocol::media::encode_auto_rate_panel_json;
use pico_protocol::messages::{ChangeConfigEvent, EventMessage};
use pico_protocol::tracking::{
    BinocularGazeData, ControllerButtonEvent, DevicePoseEvent, EYE_COMBINED_TRACKED,
    EYE_STATUS_FULL_TRACKED, EyeFov, EyeGazeData2D, EyeTrackingDataEvent, EyeTrackingDataKhr,
    FacialSimulationDataEvent, FovChangedEvent, HAND_AIM_STATUS_COMPUTED_VALID,
    HAND_AIM_STATUS_INDEX_PINCHING, HAND_JOINT_COUNT, HandAimState, HandInteractionAction,
    HandInteractionState, HandJoint, HandJointLocationsEvent, HandJointVelocity, HandPosef,
    IpdChangedEvent, PICO_BLEND_SHAPE_COUNT, PICO_BLEND_SHAPE_NAMES, PICO_VISEME_COUNT,
    PicoBlendShapeIndex, SESSION_CONTROL_NOTIFY_PREFIX, SessionControlEvent, SingleHandData,
    SyncManagerStatsEvent, TrackedDevicePose, TrackedDeviceType, UpdateLocalSpaceHeightEvent,
    ViewLocationsEvent, WireMotionParam, WireQuatf, WireVec2f, WireVec3f,
    decode_session_control_event, encode_session_control_event, encode_session_control_mux_frame,
};
use prost::Message;

#[test]
fn tracking_control_channel_0x20c9_and_wire_tag_traps() {
    // 1) EyeTrackingDataKhr (1=pos, 2=quat) vs HandPosef (1=quat, 2=pos) 字节级顺序反向校验
    let eye_pose = EyeTrackingDataKhr {
        position_m: Some(WireVec3f {
            x: 0.1,
            y: 1.5,
            z: -0.2,
        }),
        orientation_xyzw: Some(WireQuatf {
            qx: 0.0,
            qy: 0.0,
            qz: 0.0,
            qw: 1.0,
        }),
    };
    let hand_pose = HandPosef {
        orientation_xyzw: Some(WireQuatf {
            qx: 0.0,
            qy: 0.0,
            qz: 0.0,
            qw: 1.0,
        }),
        position_m: Some(WireVec3f {
            x: 0.1,
            y: 1.5,
            z: -0.2,
        }),
    };
    let eye_raw = eye_pose.encode_to_vec();
    let hand_raw = hand_pose.encode_to_vec();
    // EyeHeadPosef: tag 1 (0x0A) 长度为 15B (3 * (1+4)), tag 2 (0x12) 长度为 5B (仅 qw=1.0)
    assert_eq!(eye_raw[0], 0x0A);
    assert_eq!(eye_raw[1], 15);
    assert_eq!(eye_raw[17], 0x12);
    assert_eq!(eye_raw[18], 5);
    // HandPosef: tag 1 (0x0A) 长度为 5B (仅 qw=1.0), tag 2 (0x12) 长度为 15B (pos)
    assert_eq!(hand_raw[0], 0x0A);
    assert_eq!(hand_raw[1], 5);
    assert_eq!(hand_raw[7], 0x12);
    assert_eq!(hand_raw[8], 15);

    // 2) FovChangedEvent 线缆原生 OpenXR 弧度直通与非法视锥拒绝（真机实测值）
    let fov_ev = FovChangedEvent {
        eye_fovs: vec![
            EyeFov {
                eye_id: 1,
                angle_left: -0.916_273,
                angle_right: 0.741_741,
                angle_up: 0.752_371,
                angle_down: -0.752_371,
            },
            EyeFov {
                eye_id: 2,
                angle_left: -0.741_741,
                angle_right: 0.916_273,
                angle_up: 0.752_371,
                angle_down: -0.752_371,
            },
        ],
    };
    let left_rad = fov_ev.eye_fovs[0].to_radians_fov().unwrap();
    assert!((left_rad[0] - (-0.916_273)).abs() < 1e-6);
    assert!((left_rad[1] - 0.741_741).abs() < 1e-6);
    assert!((left_rad[2] - 0.752_371).abs() < 1e-6);
    assert!((left_rad[3] - (-0.752_371)).abs() < 1e-6);
    let right_rad = fov_ev.eye_fovs[1].to_radians_fov().unwrap();
    assert!((right_rad[0] - (-0.741_741)).abs() < 1e-6);
    assert!((right_rad[1] - 0.916_273).abs() < 1e-6);
    assert!(
        EyeFov {
            eye_id: 1,
            angle_left: -core::f32::consts::FRAC_PI_2,
            angle_right: 0.74,
            angle_up: 0.75,
            angle_down: -0.75,
        }
        .to_radians_fov()
        .is_none(),
        ">= pi/2 退化半视场角必须被拒绝"
    );

    // 3) SyncManagerStatsEvent.2 必须是 fixed64 (double LE, wire type 1 -> key = 0x11)
    let sync_ev = SyncManagerStatsEvent {
        hmd_vsync_timestamp_ns: 106_739_029_348_343,
        estimated_refresh_hz: 90.0,
        vsync_phase_or_interval_ns: 11_111_111,
    };
    let sync_raw = sync_ev.encode_to_vec();
    let hz_bytes = 90.0_f64.to_le_bytes();
    let mut expected_tag2 = Vec::with_capacity(9);
    expected_tag2.push(0x11);
    expected_tag2.extend_from_slice(&hz_bytes);
    assert!(sync_raw.windows(9).any(|w| w == expected_tag2.as_slice()));

    // 4) FacialSimulationDataEvent 52 维非字母序 packed float32 LE (208 B)
    assert_eq!(PICO_BLEND_SHAPE_NAMES.len(), PICO_BLEND_SHAPE_COUNT);
    assert_eq!(PicoBlendShapeIndex::EyeLookDownL.index(), 0);
    assert_eq!(PicoBlendShapeIndex::JawOpen.index(), 7);
    assert_eq!(PicoBlendShapeIndex::EyeBlinkL.index(), 28);
    assert_eq!(PicoBlendShapeIndex::EyeBlinkR.index(), 38);
    assert_eq!(PicoBlendShapeIndex::TongueOut.index(), 51);
    assert_eq!(PicoBlendShapeIndex::JawOpen.name(), "JawOpen");

    let mut expr = vec![0.0_f32; PICO_BLEND_SHAPE_COUNT];
    expr[PicoBlendShapeIndex::JawOpen.index()] = 0.85;
    expr[PicoBlendShapeIndex::EyeBlinkL.index()] = 0.92;
    expr[PicoBlendShapeIndex::EyeBlinkR.index()] = 0.94;
    let face_ev = FacialSimulationDataEvent {
        tracking_mode: 1,
        upper_face_valid: 1,
        lower_face_valid: 1,
        expression_weights_52: expr,
        lipsync_viseme_weights_20: vec![0.0_f32; PICO_VISEME_COUNT],
        timestamp_ns: 106_739_029_348_343,
    };
    assert_eq!(
        face_ev.expression_weights_52[PicoBlendShapeIndex::JawOpen.index()],
        0.85
    );
    assert_eq!(
        face_ev.expression_weights_52[PicoBlendShapeIndex::EyeBlinkL.index()],
        0.92
    );

    // 5) 26 关节手势 + 眼追 (NaN 瞳孔防护) + DevicePose + 光学事件全覆盖 0x20 0xC9 往返
    let mut joints = Vec::with_capacity(HAND_JOINT_COUNT);
    for idx in 0..HAND_JOINT_COUNT {
        joints.push(HandJoint {
            location_flags: 0x0F,
            pose: Some(HandPosef {
                orientation_xyzw: Some(WireQuatf {
                    qx: 0.0,
                    qy: 0.0,
                    qz: 0.0,
                    qw: 1.0,
                }),
                position_m: Some(WireVec3f {
                    x: -0.25 + idx as f32 * 0.005,
                    y: 1.15,
                    z: -0.35,
                }),
            }),
            radius_m: 0.015,
        });
    }
    let hand_ev = HandJointLocationsEvent {
        hands: vec![SingleHandData {
            is_active: 1,
            joint_locations: joints,
            joint_velocities: vec![HandJointVelocity {
                velocity_flags: 0x03,
                linear_velocity: Some(WireVec3f {
                    x: 0.12,
                    y: -0.05,
                    z: 0.03,
                }),
                angular_velocity: Some(WireVec3f {
                    x: 0.0,
                    y: 0.4,
                    z: 0.0,
                }),
            }],
            aim_state: Some(HandAimState {
                aim_status_flags: HAND_AIM_STATUS_COMPUTED_VALID | HAND_AIM_STATUS_INDEX_PINCHING,
                aim_pose: Some(hand_pose),
                index_pinch_strength: 0.88,
            }),
            interaction_state: Some(HandInteractionState {
                pinch_aim: Some(HandInteractionAction {
                    is_valid: true,
                    is_tracked: true,
                    is_ready: true,
                    analog_value: 0.88,
                    pose: Some(hand_pose),
                }),
                poke: None,
                pinch_value: None,
                grasp_value: None,
            }),
            hand_id: 1,
            timestamp_ns: 106_739_029_348_343,
        }],
    };

    let eye_ev = EyeTrackingDataEvent {
        timestamp_ns: 106_739_029_348_343,
        et_khr_available: true,
        et_khr: Some(eye_pose),
        eye_tracking_active: true,
        binocular_gaze_data: Some(BinocularGazeData {
            left_eye_status_mask: EYE_STATUS_FULL_TRACKED,
            right_eye_status_mask: EYE_STATUS_FULL_TRACKED,
            combined_status_mask: EYE_COMBINED_TRACKED,
            left_gaze_origin_m: Some(WireVec3f {
                x: -0.031,
                y: 0.0,
                z: 0.0,
            }),
            right_gaze_origin_m: Some(WireVec3f {
                x: 0.031,
                y: 0.0,
                z: 0.0,
            }),
            combined_gaze_origin_m: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            }),
            left_gaze_dir: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: -1.0,
            }),
            right_gaze_dir: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: -1.0,
            }),
            combined_gaze_dir: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: -1.0,
            }),
            left_eye_openness: 0.98,
            right_eye_openness: 0.97,
            left_pupil_diameter_mm: f32::NAN,
            right_pupil_diameter_mm: 3.8,
            reserved_14: Vec::new(),
            reserved_15: Vec::new(),
            legacy_lhs_gaze_dir: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            }),
            legacy_gaze_valid: true,
            left_pupil_sensor_uv: Some(WireVec2f { u: 0.51, v: 0.49 }),
            right_pupil_sensor_uv: Some(WireVec2f { u: 0.49, v: 0.51 }),
        }),
        eye_gaze_2d: Some(EyeGazeData2D {
            left_gaze_x: 0.05,
            left_gaze_y: -0.02,
            right_gaze_x: -0.05,
            right_gaze_y: -0.02,
        }),
    };
    let gaze = eye_ev.binocular_gaze_data.as_ref().unwrap();
    assert!(gaze.finite_left_pupil_diameter_mm().is_none());
    assert_eq!(gaze.finite_right_pupil_diameter_mm(), Some(3.8));

    let events = vec![
        SessionControlEvent::ChangeConfig(ChangeConfigEvent {
            config_json_string: encode_auto_rate_panel_json(false, 4.5, 60_000),
        }),
        SessionControlEvent::DevicePose(DevicePoseEvent {
            poses: vec![TrackedDevicePose {
                device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                sub_index: 0,
                is_valid: true,
                timestamp_ns: 106_739_029_348_343,
                position_m: Some(WireVec3f {
                    x: 0.02,
                    y: 1.54,
                    z: -0.10,
                }),
                orientation_xyzw: Some(WireQuatf {
                    qx: 0.0,
                    qy: 0.1,
                    qz: 0.0,
                    qw: 0.994_987_4,
                }),
                linear: Some(WireMotionParam {
                    velocity: Some(WireVec3f {
                        x: 0.1,
                        y: -0.2,
                        z: 0.3,
                    }),
                    acceleration: None,
                }),
                angular: Some(WireMotionParam {
                    velocity: Some(WireVec3f {
                        x: 0.01,
                        y: 0.02,
                        z: -0.03,
                    }),
                    acceleration: None,
                }),
                location_flags: 0x0F,
            }],
        }),
        SessionControlEvent::HandJointLocations(hand_ev),
        SessionControlEvent::FacialSimulationData(face_ev),
        SessionControlEvent::FovChanged(fov_ev),
        SessionControlEvent::IpdChanged(IpdChangedEvent { ipd_meters: 0.0629 }),
        SessionControlEvent::ViewLocations(ViewLocationsEvent {
            views: vec![
                TrackedDevicePose {
                    device_type: TrackedDeviceType::EyeView.as_i32(),
                    sub_index: 1,
                    is_valid: true,
                    timestamp_ns: 106_739_029_348_343,
                    position_m: Some(WireVec3f {
                        x: -0.031_45,
                        y: 0.0,
                        z: 0.0,
                    }),
                    orientation_xyzw: Some(WireQuatf {
                        qx: 0.0,
                        qy: 0.0,
                        qz: 0.0,
                        qw: 1.0,
                    }),
                    linear: None,
                    angular: None,
                    location_flags: 0,
                },
                TrackedDevicePose {
                    device_type: TrackedDeviceType::EyeView.as_i32(),
                    sub_index: 2,
                    is_valid: true,
                    timestamp_ns: 106_739_029_348_343,
                    position_m: Some(WireVec3f {
                        x: 0.031_45,
                        y: 0.0,
                        z: 0.0,
                    }),
                    orientation_xyzw: Some(WireQuatf {
                        qx: 0.0,
                        qy: 0.0,
                        qz: 0.0,
                        qw: 1.0,
                    }),
                    linear: None,
                    angular: None,
                    location_flags: 0,
                },
            ],
            event_timestamp_ns: 106_739_029_348_343,
        }),
        SessionControlEvent::UpdateLocalSpaceHeight(UpdateLocalSpaceHeightEvent {
            floor_height_meters: -1.52,
        }),
        SessionControlEvent::SyncManagerStats(sync_ev),
        SessionControlEvent::ControllerButton(ControllerButtonEvent { controller_id: 1 }),
    ];

    for ev in events {
        let payload = encode_session_control_event(&ev);
        assert_eq!(&payload[..2], &SESSION_CONTROL_NOTIFY_PREFIX);
        assert_eq!(decode_session_control_event(&payload).unwrap(), ev);
    }

    // 含 NaN 的 EyeTrackingDataEvent 验证解码字段不丢失且非 NaN 字段完整
    let eye_mux = encode_session_control_mux_frame(
        0x04,
        &SessionControlEvent::EyeTrackingData(Box::new(eye_ev)),
    )
    .unwrap();
    let mut rx = bytes::BytesMut::from(eye_mux.as_ref());
    let frame = try_decode_mux_frame(&mut rx).unwrap().unwrap();
    match decode_session_control_event(&frame.payload).unwrap() {
        SessionControlEvent::EyeTrackingData(decoded) => {
            assert!(decoded.eye_tracking_active);
            let dg = decoded.binocular_gaze_data.unwrap();
            assert!(dg.left_pupil_diameter_mm.is_nan());
            assert_eq!(dg.finite_right_pupil_diameter_mm(), Some(3.8));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 缺少 0x20 0xC9 前缀必须报错
    assert!(decode_session_control_event(&[0x00, 0x00, 0x12, 0x00]).is_err());
}

#[test]
fn forward_compat_unknown_wire_tags_are_skipped_without_dropping_known_fields() {
    // 构造 ControllerButtonEvent: 已知 tag 2 = 2 (varint)，再追加未知扩展字段：
    // - tag 10 (varint, wire type 0): key = (10<<3)|0 = 0x50, val = 0x2A
    // - tag 11 (fixed64, wire type 1): key = (11<<3)|1 = 0x59, 8 bytes
    // - tag 12 (length-delimited, wire type 2): key = (12<<3)|2 = 0x62, len=3, "abc"
    // - tag 13 (fixed32, wire type 5): key = (13<<3)|5 = 0x6D, 4 bytes (0.5f LE)
    let mut body = ControllerButtonEvent { controller_id: 2 }.encode_to_vec();
    body.extend_from_slice(&[0x50, 0x2A]);
    body.push(0x59);
    body.extend_from_slice(&123.456_f64.to_le_bytes());
    body.extend_from_slice(&[0x62, 0x03, b'a', b'b', b'c']);
    body.push(0x6D);
    body.extend_from_slice(&0.5_f32.to_le_bytes());

    let outer = EventMessage {
        event_type: "ControllerButtonEvent".to_owned(),
        contents: body,
    }
    .encode_to_vec();
    let mut payload = Vec::with_capacity(2 + outer.len());
    payload.extend_from_slice(&SESSION_CONTROL_NOTIFY_PREFIX);
    payload.extend_from_slice(&outer);

    let decoded = decode_session_control_event(&payload).unwrap();
    assert_eq!(
        decoded,
        SessionControlEvent::ControllerButton(ControllerButtonEvent { controller_id: 2 })
    );

    // 未知 0x20 0xC9 事件类型同样前向兼容不报错
    let unknown_outer = EventMessage {
        event_type: "FutureTrackingExtensionEvent".to_owned(),
        contents: vec![0x08, 0x01],
    }
    .encode_to_vec();
    let mut unknown_payload = vec![0x20, 0xC9];
    unknown_payload.extend_from_slice(&unknown_outer);
    let mux = encode_mux_frame_bytes(0x04, &unknown_payload).unwrap();
    let mut buf = bytes::BytesMut::from(mux.as_ref());
    let frame = try_decode_mux_frame(&mut buf).unwrap().unwrap();
    assert_eq!(
        decode_session_control_event(&frame.payload).unwrap(),
        SessionControlEvent::Unknown {
            event_type: "FutureTrackingExtensionEvent".to_owned(),
            raw_contents: vec![0x08, 0x01],
        }
    );
}
