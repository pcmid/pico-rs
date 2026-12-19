use std::os::fd::AsFd as _;

use super::*;
use pico_protocol::tracking::{
    BinocularGazeData, EYE_COMBINED_TRACKED, EYE_STATUS_FULL_TRACKED, EyeFov, EyeGazeData2D,
    EyeTrackingDataKhr, HandJoint, HandJointVelocity, HandPosef, SingleHandData, WireMotionParam,
};

#[test]
fn device_and_hand_velocities_pass_through_native_wire_fields_without_pc_differentiation() {
    let shm = Arc::new(TrackingShmWriter::create("pico-native-vel-test").unwrap());
    let (mut ingestor, _rx) = TrackingIngestor::new();
    let clock_sync = ClockSyncTracker::new();

    // 1) 未携带原生速度时，即便两帧之间位移很大，PC 侧也不做数值差分造速度
    let make_pose_ev =
        |ts: u64, x: f32, ctrl_lin: Option<WireMotionParam>, ctrl_ang: Option<WireMotionParam>| {
            SessionControlEvent::DevicePose(DevicePoseEvent {
                poses: vec![
                    TrackedDevicePose {
                        device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                        sub_index: 0,
                        is_valid: true,
                        timestamp_ns: ts,
                        position_m: Some(WireVec3f { x, y: 1.6, z: 0.0 }),
                        orientation_xyzw: Some(WireQuatf {
                            qx: 0.0,
                            qy: 0.0,
                            qz: 0.0,
                            qw: 1.0,
                        }),
                        linear: None,
                        angular: None,
                        location_flags: 0x0F,
                    },
                    TrackedDevicePose {
                        device_type: TrackedDeviceType::Controller.as_i32(),
                        sub_index: 1,
                        is_valid: true,
                        timestamp_ns: ts,
                        position_m: Some(WireVec3f { x, y: 1.1, z: -0.3 }),
                        orientation_xyzw: Some(WireQuatf {
                            qx: 0.0,
                            qy: 0.0,
                            qz: 0.0,
                            qw: 1.0,
                        }),
                        linear: ctrl_lin,
                        angular: ctrl_ang,
                        location_flags: 0x0F,
                    },
                ],
            })
        };

    ingestor.ingest_event(
        1,
        &make_pose_ev(10_000_000, 0.0, None, None),
        &clock_sync,
        &shm,
    );
    ingestor.ingest_event(
        1,
        &make_pose_ev(21_111_111, 0.05, None, None),
        &clock_sync,
        &shm,
    );

    let reader = pico_ipc::shm::TrackingShmReader::from_readonly_fd(
        shm.export_readonly_fd().unwrap().as_fd(),
    )
    .unwrap();
    let no_vel = reader.read_latest_pose().unwrap();
    assert_eq!(no_vel.hmd.flags, POSE_FLAGS_TRACKED);
    assert_eq!(no_vel.left_controller.motion.flags, POSE_FLAGS_TRACKED);
    assert_eq!(
        no_vel.left_controller.motion.linear_velocity,
        Vec3f::default()
    );
    assert_eq!(
        no_vel.left_controller.motion.angular_velocity,
        Vec3f::default()
    );

    // 2) 携带原生 tag 7/8 速度时原样透传给 SHM
    ingestor.ingest_event(
        1,
        &make_pose_ev(
            32_222_222,
            0.05,
            Some(WireMotionParam {
                velocity: Some(WireVec3f {
                    x: 1.25,
                    y: -0.5,
                    z: 0.75,
                }),
                acceleration: None,
            }),
            Some(WireMotionParam {
                velocity: Some(WireVec3f {
                    x: 0.1,
                    y: -2.0,
                    z: 0.3,
                }),
                acceleration: None,
            }),
        ),
        &clock_sync,
        &shm,
    );
    let with_vel = reader.read_latest_pose().unwrap();
    assert_eq!(
        with_vel.left_controller.motion.flags,
        POSE_FLAGS_TRACKED | POSE_FLAG_LINEAR_VELOCITY_VALID | POSE_FLAG_ANGULAR_VELOCITY_VALID
    );
    assert!((with_vel.left_controller.motion.linear_velocity.x - 1.25).abs() < 1e-6);
    assert!((with_vel.left_controller.motion.angular_velocity.y - (-2.0)).abs() < 1e-6);

    // 3) 手势 26 关节原生速度（tag 3）原样透传
    let hand_ev = SessionControlEvent::HandJointLocations(HandJointLocationsEvent {
        hands: vec![SingleHandData {
            hand_id: 1,
            timestamp_ns: 33_000_000,
            is_active: 1,
            joint_locations: vec![HandJoint {
                location_flags: POSE_FLAGS_TRACKED,
                pose: Some(HandPosef {
                    orientation_xyzw: Some(WireQuatf {
                        qx: 0.0,
                        qy: 0.0,
                        qz: 0.0,
                        qw: 1.0,
                    }),
                    position_m: Some(WireVec3f {
                        x: 0.1,
                        y: 1.2,
                        z: -0.4,
                    }),
                }),
                radius_m: 0.012,
            }],
            joint_velocities: vec![HandJointVelocity {
                velocity_flags: 0x03,
                linear_velocity: Some(WireVec3f {
                    x: 0.4,
                    y: 0.5,
                    z: -0.6,
                }),
                angular_velocity: Some(WireVec3f {
                    x: -0.1,
                    y: 0.2,
                    z: 0.3,
                }),
            }],
            aim_state: None,
            interaction_state: None,
        }],
    });
    ingestor.ingest_event(1, &hand_ev, &clock_sync, &shm);
    let hand_pub = reader.read_latest_pose().unwrap();
    assert_eq!(hand_pub.left_hand.active, 1);
    assert_eq!(hand_pub.left_hand.joints[0].velocity_flags, 0x03);
    assert!((hand_pub.left_hand.joints[0].linear_velocity.x - 0.4).abs() < 1e-6);
    assert!((hand_pub.left_hand.joints[0].angular_velocity.z - 0.3).abs() < 1e-6);
}

#[test]
fn et_khr_world_gaze_pose_is_passed_through_without_double_rotation() {
    let shm = Arc::new(TrackingShmWriter::create("pico-et-khr-world-test").unwrap());
    shm.set_session_gen(1);
    let (mut ingestor, _rx) = TrackingIngestor::new();
    let clock_sync = ClockSyncTracker::new();
    let reader = pico_ipc::shm::TrackingShmReader::from_readonly_fd(
        shm.export_readonly_fd().unwrap().as_fd(),
    )
    .unwrap();

    // 先写入有效 HMD 位姿让 SHM 可发布
    ingestor.ingest_event(
        1,
        &SessionControlEvent::DevicePose(DevicePoseEvent {
            poses: vec![TrackedDevicePose {
                device_type: TrackedDeviceType::HmdPrimary.as_i32(),
                sub_index: 0,
                is_valid: true,
                timestamp_ns: 1_000_000,
                position_m: Some(WireVec3f {
                    x: 0.0,
                    y: 1.5,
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
                location_flags: 0x0F,
            }],
        }),
        &clock_sync,
        &shm,
    );

    // 模拟向右偏转 20° 的世界系 et_khr，同时 binocular_gaze_data 也带有同方向的局部向量
    let half = (20.0_f32.to_radians()) * 0.5;
    let q_khr = WireQuatf {
        qx: 0.0,
        qy: -half.sin(),
        qz: 0.0,
        qw: half.cos(),
    };
    let ev = SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent {
        timestamp_ns: 2_000_000,
        et_khr_available: true,
        et_khr: Some(EyeTrackingDataKhr {
            position_m: Some(WireVec3f {
                x: 0.02,
                y: 1.51,
                z: -0.03,
            }),
            orientation_xyzw: Some(q_khr),
        }),
        eye_tracking_active: true,
        binocular_gaze_data: Some(BinocularGazeData {
            left_eye_status_mask: EYE_STATUS_FULL_TRACKED,
            right_eye_status_mask: EYE_STATUS_FULL_TRACKED,
            combined_status_mask: EYE_COMBINED_TRACKED,
            left_gaze_origin_m: None,
            right_gaze_origin_m: None,
            combined_gaze_origin_m: Some(WireVec3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            }),
            left_gaze_dir: None,
            right_gaze_dir: None,
            combined_gaze_dir: Some(WireVec3f {
                x: 20.0_f32.to_radians().sin(),
                y: 0.0,
                z: -20.0_f32.to_radians().cos(),
            }),
            left_eye_openness: 1.0,
            right_eye_openness: 1.0,
            left_pupil_diameter_mm: 3.5,
            right_pupil_diameter_mm: 3.5,
            reserved_14: Vec::new(),
            reserved_15: Vec::new(),
            legacy_lhs_gaze_dir: None,
            legacy_gaze_valid: false,
            left_pupil_sensor_uv: None,
            right_pupil_sensor_uv: None,
        }),
        eye_gaze_2d: None,
    }));
    ingestor.ingest_event(1, &ev, &clock_sync, &shm);

    let published = reader.read_latest_pose().unwrap();
    assert_eq!(published.eye_gaze.active, 1);
    assert!((published.eye_gaze.pose.position.x - 0.02).abs() < 1e-6);
    assert!((published.eye_gaze.pose.position.y - 1.51).abs() < 1e-6);
    assert!((published.eye_gaze.pose.position.z - (-0.03)).abs() < 1e-6);
    // 必须精确等于 20° 世界系四元数，绝不二次旋转成 40°
    assert!((published.eye_gaze.pose.orientation.qy_or_y() - q_khr.qy).abs() < 1e-6);
    assert!((published.eye_gaze.pose.orientation.w - q_khr.qw).abs() < 1e-6);
}

#[test]
fn foveation_uv_clamps_bounds_holds_across_blinks_and_has_no_artificial_deadband() {
    use std::os::fd::AsFd as _;
    let shm = Arc::new(TrackingShmWriter::create("pico-foveation-filter-test").unwrap());
    shm.set_session_gen(1);
    let (mut ingestor, rx) = TrackingIngestor::new();
    let clock_sync = ClockSyncTracker::new();
    let reader = pico_ipc::shm::TrackingShmReader::from_readonly_fd(
        shm.export_readonly_fd().unwrap().as_fd(),
    )
    .unwrap();

    let fov_out = ingestor.ingest_event(
        1,
        &SessionControlEvent::FovChanged(FovChangedEvent {
            eye_fovs: vec![
                EyeFov {
                    eye_id: 1,
                    angle_left: -0.916_273,
                    angle_right: 0.741_740,
                    angle_up: 0.752_371,
                    angle_down: -0.752_371,
                },
                EyeFov {
                    eye_id: 2,
                    angle_left: -0.741_740,
                    angle_right: 0.916_273,
                    angle_up: 0.752_371,
                    angle_down: -0.752_371,
                },
            ],
        }),
        &clock_sync,
        &shm,
    );
    assert!(fov_out.optical_updated);
    let opt = reader.read_optical_config().unwrap();
    assert!((opt.left_fov.angle_left - (-0.916_273)).abs() < 1e-6);
    assert!((opt.left_fov.angle_right - 0.741_740).abs() < 1e-6);

    let send_eye = |ing: &mut TrackingIngestor,
                    active: bool,
                    openness: f32,
                    status: u32,
                    gx_l: f32,
                    gy_l: f32| {
        let ev = SessionControlEvent::EyeTrackingData(Box::new(EyeTrackingDataEvent {
            timestamp_ns: 1_000_000,
            et_khr_available: false,
            et_khr: None,
            eye_tracking_active: active,
            binocular_gaze_data: Some(BinocularGazeData {
                left_eye_status_mask: status,
                right_eye_status_mask: status,
                combined_status_mask: if status != 0 { EYE_COMBINED_TRACKED } else { 0 },
                left_gaze_origin_m: None,
                right_gaze_origin_m: None,
                combined_gaze_origin_m: None,
                left_gaze_dir: None,
                right_gaze_dir: None,
                combined_gaze_dir: None,
                left_eye_openness: openness,
                right_eye_openness: openness,
                left_pupil_diameter_mm: 3.5,
                right_pupil_diameter_mm: 3.5,
                reserved_14: Vec::new(),
                reserved_15: Vec::new(),
                legacy_lhs_gaze_dir: None,
                legacy_gaze_valid: false,
                left_pupil_sensor_uv: None,
                right_pupil_sensor_uv: None,
            }),
            eye_gaze_2d: Some(EyeGazeData2D {
                left_gaze_x: gx_l,
                left_gaze_y: gy_l,
                right_gaze_x: -gx_l,
                right_gaze_y: gy_l,
            }),
        }));
        ing.ingest_event(1, &ev, &clock_sync, &shm);
    };

    // 1) Inactive eye tracking resets cleanly to [0.5, 0.5]
    send_eye(&mut ingestor, false, 0.0, 0, -5.0, 5.0);
    assert_eq!(rx.borrow().left_foveation_uv, [0.5, 0.5]);

    // 2) Active center NDC gaze (0.0, 0.0) stays symmetrically at [0.5, 0.5]
    send_eye(&mut ingestor, true, 1.0, EYE_STATUS_FULL_TRACKED, 0.0, 0.0);
    assert_eq!(rx.borrow().left_foveation_uv, [0.5, 0.5]);
    assert_eq!(rx.borrow().right_foveation_uv, [0.5, 0.5]);

    // 3) Extreme gaze maps strictly to [0.1875, 0.8125]
    send_eye(&mut ingestor, true, 1.0, EYE_STATUS_FULL_TRACKED, 3.0, -3.0);
    let clamped = rx.borrow().left_foveation_uv;
    assert_eq!(clamped, [0.8125, 0.8125]);
    assert_eq!(rx.borrow().right_foveation_uv, [0.1875, 0.8125]);

    // 4) Blink / tracking lost holds last valid gaze instead of jumping
    send_eye(&mut ingestor, true, 0.02, 0, -2.0, 2.0);
    assert_eq!(rx.borrow().left_foveation_uv, clamped);
    send_eye(
        &mut ingestor,
        true,
        0.90,
        EYE_STATUS_CLOSED_OR_LOST,
        -2.0,
        2.0,
    );
    assert_eq!(rx.borrow().left_foveation_uv, clamped);
    send_eye(
        &mut ingestor,
        true,
        f32::NAN,
        EYE_STATUS_FULL_TRACKED,
        -2.0,
        2.0,
    );
    assert_eq!(rx.borrow().left_foveation_uv, clamped);

    // 5) 取消 0.02 死区与提前 1/256 量化：小幅眼球转动直接输出连续浮点坐标
    send_eye(
        &mut ingestor,
        true,
        1.0,
        EYE_STATUS_FULL_TRACKED,
        -0.25,
        0.10,
    );
    let moved = rx.borrow().left_foveation_uv;
    send_eye(
        &mut ingestor,
        true,
        1.0,
        EYE_STATUS_FULL_TRACKED,
        -0.24,
        0.09,
    );
    let nudged = rx.borrow().left_foveation_uv;
    assert!(
        (nudged[0] - moved[0]).abs() > 0.005 && (nudged[1] - moved[1]).abs() > 0.005,
        "small eye movement must propagate immediately without 0.02 deadband"
    );

    // 6) SyncManagerStatsEvent low avg_fps never overwrites display_period_ns
    shm.update_link_telemetry(0, 0, 11_111_111);
    let out_sync = ingestor.ingest_event(
        1,
        &SessionControlEvent::SyncManagerStats(SyncManagerStatsEvent {
            hmd_vsync_timestamp_ns: 1_000_000,
            estimated_refresh_hz: 32.0,
            vsync_phase_or_interval_ns: 24_000_000,
        }),
        &clock_sync,
        &shm,
    );
    assert_eq!(out_sync.display_period_updated_ns, None);
}

trait QuatExt {
    fn qy_or_y(&self) -> f32;
}
impl QuatExt for Quatf {
    fn qy_or_y(&self) -> f32 {
        self.y
    }
}
