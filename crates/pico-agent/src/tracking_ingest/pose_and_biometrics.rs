use std::sync::Arc;
use std::time::Instant;

use pico_ipc::shm::{
    EyeGazeState, FACIAL_EXPRESSION_COUNT, FacialSimulationState, HAND_JOINT_COUNT,
    HandJointSample, HandSkeletonState, Posef, Quatf, TrackingShmWriter, Vec3f,
};
use pico_ipc::time::MonotonicNs;
use pico_protocol::media::{
    FOVEATION_SCREEN_S_MAX, FOVEATION_SCREEN_S_MIN, FOVEATION_UV_MAX, FOVEATION_UV_MIN,
};
use pico_protocol::tracking::{
    DevicePoseEvent, EYE_STATUS_CLOSED_OR_LOST, EyeTrackingDataEvent, FacialSimulationDataEvent,
    HandJointLocationsEvent, TrackedDeviceType,
};

use super::optical_and_math::{
    decode_tracked_motion_state, normalize_vec3, quat_from_neg_z_forward, quat_rotate_vec3,
    vec3_add, wire_quat_opt, wire_vec3_opt,
};
use super::{TrackingIngestOutcome, TrackingIngestor};

const HAND_VEL_FLAG_LINEAR_VALID: u32 = 1 << 0;
const HAND_VEL_FLAG_ANGULAR_VALID: u32 = 1 << 1;

/// 眨眼瞬态保护阈值：睁眼度低于该值时保持上一有效注视点，避免眨眼触发整屏网格跳变。
const FOVEATION_MIN_EYE_OPENNESS: f32 = 0.15;

const fn is_single_eye_gaze_tracked(status_mask: u32, openness: f32) -> bool {
    (status_mask & !EYE_STATUS_CLOSED_OR_LOST) != 0
        && openness.is_finite()
        && openness >= FOVEATION_MIN_EYE_OPENNESS
}

impl TrackingIngestor {
    pub(super) fn handle_device_pose(
        &mut self,
        session_gen: u64,
        ev: &DevicePoseEvent,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        // 优先选用 (1, 0) HMD 主位姿，其次 (4, 0) HMD 预测位姿
        let hmd_entry = ev
            .poses
            .iter()
            .find(|p| p.device_type == TrackedDeviceType::HmdPrimary.as_i32() && p.sub_index == 0)
            .or_else(|| {
                ev.poses.iter().find(|p| {
                    p.device_type == TrackedDeviceType::HmdPredicted.as_i32() && p.sub_index == 0
                })
            });

        let now_instant = Instant::now();
        self.pose_arrival_instants.push_back(now_instant);
        while self.pose_arrival_instants.len() > 120 {
            self.pose_arrival_instants.pop_front();
        }
        while let Some(&front) = self.pose_arrival_instants.front() {
            if now_instant.duration_since(front).as_secs_f32() > 2.0 {
                self.pose_arrival_instants.pop_front();
            } else {
                break;
            }
        }

        // `PoseFrameData.sample_time` 直接使用宿主机单调接收时间，不再用 `ClockSync` 折算覆盖，
        // 避免首收敛或 500ms 截断导致位姿时间戳回跳；头显原始时间戳原样写入 `headset_timestamp_ns` 透传 60B 包头。
        let now_host_mono = MonotonicNs::now();
        if let Some(entry) = hmd_entry {
            self.aligned_timestamps.hmd = Some(now_host_mono);
            self.current_pose.sample_time = now_host_mono;
            self.current_pose.headset_timestamp_ns = entry.timestamp_ns;

            if entry.is_valid
                && let Some(motion) = decode_tracked_motion_state(entry)
            {
                let pose = motion.pose;
                self.current_pose.hmd = motion;
                self.has_hmd_pose = true;

                self.vr_pose.hmd_quat_xyzw = [
                    pose.orientation.x,
                    pose.orientation.y,
                    pose.orientation.z,
                    pose.orientation.w,
                ];
                self.vr_pose.hmd_pos_xyz = [pose.position.x, pose.position.y, pose.position.z];
                self.vr_pose.hmd_timestamp_ns = entry.timestamp_ns;
                self.vr_pose.host_received_at_ns = now_host_mono.as_ns();
                self.vr_pose.valid = true;
                self.vr_pose_tx.send_replace(self.vr_pose);
            } else {
                self.current_pose.hmd.flags = 0;
            }
        }

        // 处理可选手柄位姿条目：直接透传头显线缆自带的原生位姿与线/角速度（不做 PC 侧数值差分/EMA）。
        for ctrl in &ev.poses {
            if ctrl.device_type != TrackedDeviceType::Controller.as_i32() {
                continue;
            }
            match ctrl.sub_index {
                1 => {
                    self.aligned_timestamps.left_controller = Some(now_host_mono);
                    if ctrl.is_valid
                        && let Some(motion) = decode_tracked_motion_state(ctrl)
                    {
                        self.current_pose.left_controller.motion = motion;
                        self.current_pose.left_controller.active = 1;
                    } else {
                        self.current_pose.left_controller.motion.flags = 0;
                        self.current_pose.left_controller.active = 0;
                    }
                }
                2 => {
                    self.aligned_timestamps.right_controller = Some(now_host_mono);
                    if ctrl.is_valid
                        && let Some(motion) = decode_tracked_motion_state(ctrl)
                    {
                        self.current_pose.right_controller.motion = motion;
                        self.current_pose.right_controller.active = 1;
                    } else {
                        self.current_pose.right_controller.motion.flags = 0;
                        self.current_pose.right_controller.active = 0;
                    }
                }
                _ => continue,
            }
        }

        if self.has_hmd_pose {
            shm_writer.publish_pose(session_gen, &self.current_pose);
            TrackingIngestOutcome {
                pose_published: true,
                ..TrackingIngestOutcome::default()
            }
        } else {
            TrackingIngestOutcome::default()
        }
    }

    pub(super) fn handle_eye_tracking(
        &mut self,
        session_gen: u64,
        ev: &EyeTrackingDataEvent,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        let now_host_mono = MonotonicNs::now();
        self.aligned_timestamps.eye = Some(now_host_mono);
        if self.current_pose.sample_time.as_ns() == 0 {
            self.current_pose.sample_time = now_host_mono;
        }
        let mut eye_state = EyeGazeState::default();
        if let Some(gaze) = ev.binocular_gaze_data.as_ref() {
            // 防护偶发 NaN 瞳孔值（不阻断视线向量解析）
            let _ = gaze.finite_left_pupil_diameter_mm();
            let _ = gaze.finite_right_pupil_diameter_mm();
        }
        // `et_khr`（tag 1002）本身就是头显 OpenXR `XR_EXT_eye_gaze_interaction` 的世界系 3D 眼动射线位姿，
        // 严禁当成头显位姿再左乘局部 `combined_gaze_dir` 导致偏角翻倍。
        if ev.et_khr_available
            && let Some(khr) = ev.et_khr
            && let (Some(pos), Some(ori)) = (
                wire_vec3_opt(khr.position_m),
                wire_quat_opt(khr.orientation_xyzw),
            )
        {
            eye_state = EyeGazeState {
                pose: Posef {
                    orientation: ori,
                    position: pos,
                },
                active: 1,
                _pad: [0; 3],
            };
        } else if !ev.et_khr_available
            && ev.eye_tracking_active
            && let Some(gaze) = ev.binocular_gaze_data.as_ref()
            && gaze.combined_status_mask != 0
        {
            let hmd_pose = self.current_pose.hmd.pose;
            let local_origin = wire_vec3_opt(gaze.combined_gaze_origin_m).unwrap_or_default();
            let local_dir = wire_vec3_opt(gaze.combined_gaze_dir).unwrap_or(Vec3f {
                x: 0.0,
                y: 0.0,
                z: -1.0,
            });
            if let Some(world_dir) =
                normalize_vec3(quat_rotate_vec3(hmd_pose.orientation, local_dir))
            {
                let world_origin = vec3_add(
                    hmd_pose.position,
                    quat_rotate_vec3(hmd_pose.orientation, local_origin),
                );
                eye_state = EyeGazeState {
                    pose: Posef {
                        orientation: quat_from_neg_z_forward(world_dir),
                        position: world_origin,
                    },
                    active: 1,
                    _pad: [0; 3],
                };
            }
        }

        self.current_pose.eye_gaze = eye_state;

        if !ev.eye_tracking_active {
            self.held_left_foveation_uv = [0.5, 0.5];
            self.held_right_foveation_uv = [0.5, 0.5];
            let center = [0.5, 0.5];
            if self.vr_pose.left_foveation_uv != center || self.vr_pose.right_foveation_uv != center
            {
                self.vr_pose.left_foveation_uv = center;
                self.vr_pose.right_foveation_uv = center;
                self.vr_pose_tx.send_replace(self.vr_pose);
            }
        } else if let Some(gaze_2d) = ev.eye_gaze_2d {
            let (left_eye_open, right_eye_open) = match ev.binocular_gaze_data.as_ref() {
                Some(b) => (
                    is_single_eye_gaze_tracked(b.left_eye_status_mask, b.left_eye_openness),
                    is_single_eye_gaze_tracked(b.right_eye_status_mask, b.right_eye_openness),
                ),
                None => (true, true),
            };

            if left_eye_open && gaze_2d.left_gaze_x.is_finite() && gaze_2d.left_gaze_y.is_finite() {
                self.held_left_foveation_uv = project_ndc_gaze_to_clamped_foveation_uv(
                    gaze_2d.left_gaze_x,
                    gaze_2d.left_gaze_y,
                );
            }
            if right_eye_open
                && gaze_2d.right_gaze_x.is_finite()
                && gaze_2d.right_gaze_y.is_finite()
            {
                self.held_right_foveation_uv = project_ndc_gaze_to_clamped_foveation_uv(
                    gaze_2d.right_gaze_x,
                    gaze_2d.right_gaze_y,
                );
            }

            if self.vr_pose.left_foveation_uv != self.held_left_foveation_uv
                || self.vr_pose.right_foveation_uv != self.held_right_foveation_uv
            {
                self.vr_pose.left_foveation_uv = self.held_left_foveation_uv;
                self.vr_pose.right_foveation_uv = self.held_right_foveation_uv;
                self.vr_pose_tx.send_replace(self.vr_pose);
            }
        }

        if self.has_hmd_pose {
            shm_writer.publish_pose(session_gen, &self.current_pose);
            TrackingIngestOutcome {
                pose_published: true,
                ..TrackingIngestOutcome::default()
            }
        } else {
            TrackingIngestOutcome::default()
        }
    }

    pub(super) fn handle_hand_joints(
        &mut self,
        session_gen: u64,
        ev: &HandJointLocationsEvent,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        let now_host_mono = MonotonicNs::now();
        for hand in &ev.hands {
            let target = match hand.hand_id {
                1 => {
                    self.aligned_timestamps.left_hand = Some(now_host_mono);
                    &mut self.current_pose.left_hand
                }
                2 => {
                    self.aligned_timestamps.right_hand = Some(now_host_mono);
                    &mut self.current_pose.right_hand
                }
                _ => continue,
            };
            if self.current_pose.sample_time.as_ns() == 0 {
                self.current_pose.sample_time = now_host_mono;
            }
            let mut skeleton = HandSkeletonState::default();
            if hand.is_active != 0 && !hand.joint_locations.is_empty() {
                skeleton.active = 1;
                for (idx, (dst, src)) in skeleton
                    .joints
                    .iter_mut()
                    .take(HAND_JOINT_COUNT)
                    .zip(hand.joint_locations.iter())
                    .enumerate()
                {
                    let pose = src
                        .pose
                        .and_then(|hp| {
                            let ori = wire_quat_opt(hp.orientation_xyzw)?;
                            let pos = wire_vec3_opt(hp.position_m)?;
                            Some(Posef {
                                orientation: ori,
                                position: pos,
                            })
                        })
                        .unwrap_or(Posef {
                            orientation: Quatf {
                                x: 0.0,
                                y: 0.0,
                                z: 0.0,
                                w: 1.0,
                            },
                            position: Vec3f::default(),
                        });
                    let mut velocity_flags = 0u32;
                    let mut linear_velocity = Vec3f::default();
                    let mut angular_velocity = Vec3f::default();
                    if let Some(vel) = hand.joint_velocities.get(idx) {
                        if (vel.velocity_flags & u64::from(HAND_VEL_FLAG_LINEAR_VALID)) != 0
                            && let Some(lv) = wire_vec3_opt(vel.linear_velocity)
                        {
                            velocity_flags |= HAND_VEL_FLAG_LINEAR_VALID;
                            linear_velocity = lv;
                        }
                        if (vel.velocity_flags & u64::from(HAND_VEL_FLAG_ANGULAR_VALID)) != 0
                            && let Some(av) = wire_vec3_opt(vel.angular_velocity)
                        {
                            velocity_flags |= HAND_VEL_FLAG_ANGULAR_VALID;
                            angular_velocity = av;
                        }
                    }
                    *dst = HandJointSample {
                        pose,
                        radius: if src.radius_m.is_finite() && src.radius_m > 0.0 {
                            src.radius_m
                        } else {
                            0.015
                        },
                        flags: src.location_flags,
                        velocity_flags,
                        linear_velocity,
                        angular_velocity,
                    };
                }
            }
            *target = skeleton;
        }

        if self.has_hmd_pose {
            shm_writer.publish_pose(session_gen, &self.current_pose);
            TrackingIngestOutcome {
                pose_published: true,
                ..TrackingIngestOutcome::default()
            }
        } else {
            TrackingIngestOutcome::default()
        }
    }

    pub(super) fn handle_facial_simulation(
        &mut self,
        session_gen: u64,
        ev: &FacialSimulationDataEvent,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        let now_host_mono = MonotonicNs::now();
        self.aligned_timestamps.face = Some(now_host_mono);
        if self.current_pose.sample_time.as_ns() == 0 {
            self.current_pose.sample_time = now_host_mono;
        }
        let mut facial = FacialSimulationState {
            tracking_mode: ev.tracking_mode,
            upper_face_valid: u8::from(ev.upper_face_valid != 0),
            lower_face_valid: u8::from(ev.lower_face_valid != 0),
            active: u8::from(ev.upper_face_valid != 0 || ev.lower_face_valid != 0),
            ..FacialSimulationState::default()
        };
        for (dst, &w) in facial
            .weights
            .iter_mut()
            .take(FACIAL_EXPRESSION_COUNT)
            .zip(ev.expression_weights_52.iter())
        {
            *dst = if w.is_finite() {
                w.clamp(0.0, 1.0)
            } else {
                0.0
            };
        }
        self.current_pose.facial = facial;

        if self.has_hmd_pose {
            shm_writer.publish_pose(session_gen, &self.current_pose);
            TrackingIngestOutcome {
                pose_published: true,
                ..TrackingIngestOutcome::default()
            }
        } else {
            TrackingIngestOutcome::default()
        }
    }
}

/// 将头显 `EyeGazeData2D` 单眼归一化 NDC 注视点（`[-1.0, +1.0]`，`+x` 向右，`+y` 向上）
/// 映射为官方 ET-AADT 第一级网格中心 `(u, v) in [0.1875, 0.8125]^2`（顶向下 UV 坐标系）。
fn project_ndc_gaze_to_clamped_foveation_uv(gaze_x: f32, gaze_y: f32) -> [f32; 2] {
    let u = if gaze_x.is_finite() {
        let s_x = (0.5 * (gaze_x + 1.0)).clamp(FOVEATION_SCREEN_S_MIN, FOVEATION_SCREEN_S_MAX);
        (1.5 * s_x - 0.25).clamp(FOVEATION_UV_MIN, FOVEATION_UV_MAX)
    } else {
        0.5
    };
    let v = if gaze_y.is_finite() {
        let s_y = (0.5 * (1.0 - gaze_y)).clamp(FOVEATION_SCREEN_S_MIN, FOVEATION_SCREEN_S_MAX);
        (1.5 * s_y - 0.25).clamp(FOVEATION_UV_MIN, FOVEATION_UV_MAX)
    } else {
        0.5
    };
    [u, v]
}
