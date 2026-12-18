//! 阶段 2 `Ch 0x04`（`0x20 0xC9`）90 Hz 高频追踪、眼追、26 关节手势、52 维面捕、
//! 动态光学与 VSync 同步接入模块。
//!
//! - 由 `DaemonCore` 单任务独占持有（零内部 `Mutex`），严格受 `MediaSessionGate` 世代门控；
//! - 将实时位姿、眼追、26 关节手势、52 维面捕写入 `PICOTRK2` 高频位姿槽，
//!   将 `FovChangedEvent`（原生 OpenXR 弧度）、`IpdChangedEvent`、`ViewLocationsEvent`、
//!   `UpdateLocalSpaceHeightEvent` 写入独立的 `OpticalShmSlot`；
//! - 同步维护 [`VrRenderPoseSnapshot`] 供 VR 双目视频编码器回填 60B 包头（`+q`、位置、逐眼注视点、头显单调时钟 ns）。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use pico_ipc::shm::{
    EyeFovRad, EyeGazeState, FACIAL_EXPRESSION_COUNT, FacialSimulationState, HAND_JOINT_COUNT,
    HandJointSample, HandSkeletonState, MotionPoseState, OPTICAL_FLAG_FLOOR_HEIGHT_VALID,
    OPTICAL_FLAG_FOV_VALID, OPTICAL_FLAG_IPD_VALID, OPTICAL_FLAG_VIEW_LOCATIONS_VALID,
    OpticalConfigData, PoseFrameData, Posef, Quatf, TrackingShmWriter, Vec3f,
};
use pico_ipc::time::MonotonicNs;
use pico_protocol::media::{FOVEATION_SCREEN_S_MAX, FOVEATION_SCREEN_S_MIN};
pub use pico_protocol::media::{FOVEATION_UV_MAX, FOVEATION_UV_MIN};
use pico_protocol::tracking::{
    DevicePoseEvent, EYE_STATUS_CLOSED_OR_LOST, EyeTrackingDataEvent, FacialSimulationDataEvent,
    FovChangedEvent, HandJointLocationsEvent, IpdChangedEvent, SessionControlEvent,
    SyncManagerStatsEvent, TrackedDevicePose, TrackedDeviceType, UpdateLocalSpaceHeightEvent,
    ViewLocationsEvent, WireQuatf, WireVec3f, decode_session_control_event,
};
use tokio::sync::watch;

use crate::protocol_session::ClockSyncTracker;

const POSE_FLAG_ORIENTATION_VALID: u32 = 1 << 0;
const POSE_FLAG_POSITION_VALID: u32 = 1 << 1;
const POSE_FLAG_ORIENTATION_TRACKED: u32 = 1 << 2;
const POSE_FLAG_POSITION_TRACKED: u32 = 1 << 3;
const POSE_FLAG_LINEAR_VELOCITY_VALID: u32 = 1 << 4;
const POSE_FLAG_ANGULAR_VELOCITY_VALID: u32 = 1 << 5;

const POSE_FLAGS_TRACKED: u32 = POSE_FLAG_ORIENTATION_VALID
    | POSE_FLAG_POSITION_VALID
    | POSE_FLAG_ORIENTATION_TRACKED
    | POSE_FLAG_POSITION_TRACKED;

const HAND_VEL_FLAG_LINEAR_VALID: u32 = 1 << 0;
const HAND_VEL_FLAG_ANGULAR_VALID: u32 = 1 << 1;

/// 眨眼瞬态保护阈值：睁眼度低于该值时保持上一有效注视点，避免眨眼触发整屏网格跳变。
const FOVEATION_MIN_EYE_OPENNESS: f32 = 0.15;

const fn is_single_eye_gaze_tracked(status_mask: u32, openness: f32) -> bool {
    (status_mask & !EYE_STATUS_CLOSED_OR_LOST) != 0
        && openness.is_finite()
        && openness >= FOVEATION_MIN_EYE_OPENNESS
}

/// 供 VR 双目视频编码器实时读取的渲染位姿与逐眼 AADT 注视中心快照。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VrRenderPoseSnapshot {
    /// 上行 `DevicePoseEvent.6` 原始单位四元数 `+q`（按官方双端契约原样写入 60B 包头 `[4..20]`）。
    pub hmd_quat_xyzw: [f32; 4],
    pub hmd_pos_xyz: [f32; 3],
    /// 头显原始 `CLOCK_MONOTONIC` 纳秒时间戳（原样回显至 60B 包头偏移 `[40..48]`）。
    pub hmd_timestamp_ns: u64,
    /// 宿主机收到该位姿时的单调时钟纳秒，用于估算 60B 包头 `pose_age_ms`。
    pub host_received_at_ns: i64,
    /// 逐眼 AADT 注视中心归一化坐标 `(u, v) in [0.1875, 0.8125]^2`（连续值；按当前单眼分辨率的唯一一次色度网格对齐在编码提交前执行）。
    pub left_foveation_uv: [f32; 2],
    pub right_foveation_uv: [f32; 2],
    pub valid: bool,
}

impl Default for VrRenderPoseSnapshot {
    fn default() -> Self {
        Self {
            hmd_quat_xyzw: [0.0, 0.0, 0.0, 1.0],
            hmd_pos_xyz: [0.0, 1.5, 0.0],
            hmd_timestamp_ns: 0,
            host_received_at_ns: 0,
            left_foveation_uv: [0.5, 0.5],
            right_foveation_uv: [0.5, 0.5],
            valid: false,
        }
    }
}

/// 单帧追踪接入结果摘要（供 `DaemonCore` 决定是否刷新遥测）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrackingIngestOutcome {
    pub pose_published: bool,
    pub optical_updated: bool,
    pub display_period_updated_ns: Option<u64>,
}

/// 各追踪子系统在宿主机收到样本时的单调时钟记录（不经 `ClockSync` 折算覆盖，避免突跳）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlignedTrackingTimestamps {
    pub hmd: Option<MonotonicNs>,
    pub left_controller: Option<MonotonicNs>,
    pub right_controller: Option<MonotonicNs>,
    pub eye: Option<MonotonicNs>,
    pub left_hand: Option<MonotonicNs>,
    pub right_hand: Option<MonotonicNs>,
    pub face: Option<MonotonicNs>,
}

/// 90 Hz 高频追踪与动态光学状态汇合器。
pub struct TrackingIngestor {
    current_pose: PoseFrameData,
    has_hmd_pose: bool,
    aligned_timestamps: AlignedTrackingTimestamps,
    optical: OpticalConfigData,
    held_left_foveation_uv: [f32; 2],
    held_right_foveation_uv: [f32; 2],
    vr_pose: VrRenderPoseSnapshot,
    vr_pose_tx: watch::Sender<VrRenderPoseSnapshot>,
    pose_arrival_instants: VecDeque<Instant>,
    reported_refresh_hz: f32,
}

impl TrackingIngestor {
    pub fn new() -> (Self, watch::Receiver<VrRenderPoseSnapshot>) {
        let initial = VrRenderPoseSnapshot::default();
        let (vr_pose_tx, vr_pose_rx) = watch::channel(initial);
        (
            Self {
                current_pose: PoseFrameData::default(),
                has_hmd_pose: false,
                aligned_timestamps: AlignedTrackingTimestamps::default(),
                optical: OpticalConfigData::default(),
                held_left_foveation_uv: [0.5, 0.5],
                held_right_foveation_uv: [0.5, 0.5],
                vr_pose: initial,
                vr_pose_tx,
                pose_arrival_instants: VecDeque::with_capacity(128),
                reported_refresh_hz: 0.0,
            },
            vr_pose_rx,
        )
    }

    pub fn subscribe_vr_pose(&self) -> watch::Receiver<VrRenderPoseSnapshot> {
        self.vr_pose_tx.subscribe()
    }

    /// Inspect latest host-monotonic receive timestamps across all 5 tracking subsystems.
    pub const fn aligned_timestamps(&self) -> AlignedTrackingTimestamps {
        self.aligned_timestamps
    }

    /// Inspect latest VR render pose and sanitized per-eye foveation snapshot.
    pub const fn latest_vr_pose_snapshot(&self) -> VrRenderPoseSnapshot {
        self.vr_pose
    }

    /// 会话断开或切换世代时彻底清空追踪、光学与频率窗口状态。
    pub fn reset(&mut self) {
        self.current_pose = PoseFrameData::default();
        self.has_hmd_pose = false;
        self.aligned_timestamps = AlignedTrackingTimestamps::default();
        self.optical = OpticalConfigData::default();
        self.held_left_foveation_uv = [0.5, 0.5];
        self.held_right_foveation_uv = [0.5, 0.5];
        self.vr_pose = VrRenderPoseSnapshot::default();
        self.vr_pose_tx.send_replace(self.vr_pose);
        self.pose_arrival_instants.clear();
        self.reported_refresh_hz = 0.0;
    }

    /// 返回当前实际观测到的 90 Hz 追踪帧率（无活跃上行时回退为 `0.0`）。
    pub fn measured_tracking_hz(&self) -> f32 {
        let now = Instant::now();
        let recent_count = self
            .pose_arrival_instants
            .iter()
            .filter(|ts| now.duration_since(**ts).as_secs_f32() <= 1.5)
            .count();
        if recent_count >= 2 {
            let first = self
                .pose_arrival_instants
                .iter()
                .find(|ts| now.duration_since(**ts).as_secs_f32() <= 1.5)
                .copied();
            let last = self.pose_arrival_instants.back().copied();
            if let (Some(f), Some(l)) = (first, last) {
                let span_s = l.duration_since(f).as_secs_f32();
                if span_s >= 0.005 {
                    let hz = ((recent_count - 1) as f32) / span_s;
                    if hz.is_finite() && hz > 0.0 {
                        return hz.min(240.0);
                    }
                }
            }
        }
        if recent_count > 0 && self.reported_refresh_hz > 0.0 {
            return self.reported_refresh_hz;
        }
        0.0
    }

    /// 解析一条 `Ch 0x04`（`0x20 0xC9` 前缀）载荷并同步写入 `PICOTRK2` 与 VR 位姿快照。
    pub fn ingest_raw_control_payload(
        &mut self,
        session_gen: u64,
        raw_payload: &[u8],
        clock_sync: &ClockSyncTracker,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        let Ok(event) = decode_session_control_event(raw_payload) else {
            tracing::debug!(
                len = raw_payload.len(),
                "ignoring malformed 0x20C9 tracking control track payload"
            );
            return TrackingIngestOutcome::default();
        };
        self.ingest_event(session_gen, &event, clock_sync, shm_writer)
    }

    pub fn ingest_event(
        &mut self,
        session_gen: u64,
        event: &SessionControlEvent,
        clock_sync: &ClockSyncTracker,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        if session_gen == 0 {
            return TrackingIngestOutcome::default();
        }
        let _ = clock_sync;
        match event {
            SessionControlEvent::DevicePose(ev) => {
                self.handle_device_pose(session_gen, ev, shm_writer)
            }
            SessionControlEvent::EyeTrackingData(ev) => {
                self.handle_eye_tracking(session_gen, ev, shm_writer)
            }
            SessionControlEvent::HandJointLocations(ev) => {
                self.handle_hand_joints(session_gen, ev, shm_writer)
            }
            SessionControlEvent::FacialSimulationData(ev) => {
                self.handle_facial_simulation(session_gen, ev, shm_writer)
            }
            SessionControlEvent::FovChanged(ev) => {
                self.handle_fov_changed(session_gen, ev, shm_writer)
            }
            SessionControlEvent::IpdChanged(ev) => {
                self.handle_ipd_changed(session_gen, ev, shm_writer)
            }
            SessionControlEvent::ViewLocations(ev) => {
                self.handle_view_locations(session_gen, ev, shm_writer)
            }
            SessionControlEvent::UpdateLocalSpaceHeight(ev) => {
                self.handle_floor_height(session_gen, ev, shm_writer)
            }
            SessionControlEvent::SyncManagerStats(ev) => self.handle_sync_manager_stats(ev),
            SessionControlEvent::ControllerButton(ev) => {
                tracing::trace!(
                    controller_id = ev.controller_id,
                    "received controller reset/button event"
                );
                TrackingIngestOutcome::default()
            }
            SessionControlEvent::ChangeConfig(_) | SessionControlEvent::Unknown { .. } => {
                TrackingIngestOutcome::default()
            }
        }
    }

    fn handle_device_pose(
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

    fn handle_eye_tracking(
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

    fn handle_hand_joints(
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

    fn handle_facial_simulation(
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

    fn handle_fov_changed(
        &mut self,
        session_gen: u64,
        ev: &FovChangedEvent,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        let mut got_left = false;
        let mut got_right = false;
        for eye in &ev.eye_fovs {
            let Some(rad) = eye.to_radians_fov() else {
                continue;
            };
            let fov = EyeFovRad {
                angle_left: rad[0],
                angle_right: rad[1],
                angle_up: rad[2],
                angle_down: rad[3],
            };
            match eye.eye_id {
                1 => {
                    self.optical.left_fov = fov;
                    got_left = true;
                }
                2 => {
                    self.optical.right_fov = fov;
                    got_right = true;
                }
                _ => {}
            }
        }
        if got_left && got_right {
            self.optical.flags |= OPTICAL_FLAG_FOV_VALID;
            shm_writer.update_optical_config(session_gen, &self.optical);
            return TrackingIngestOutcome {
                optical_updated: true,
                ..TrackingIngestOutcome::default()
            };
        }
        TrackingIngestOutcome::default()
    }

    fn handle_ipd_changed(
        &mut self,
        session_gen: u64,
        ev: &IpdChangedEvent,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        if ev.ipd_meters.is_finite() && (0.04..=0.09).contains(&ev.ipd_meters) {
            self.optical.ipd_meters = ev.ipd_meters;
            self.optical.flags |= OPTICAL_FLAG_IPD_VALID;
            shm_writer.update_optical_config(session_gen, &self.optical);
            return TrackingIngestOutcome {
                optical_updated: true,
                ..TrackingIngestOutcome::default()
            };
        }
        TrackingIngestOutcome::default()
    }

    fn handle_view_locations(
        &mut self,
        session_gen: u64,
        ev: &ViewLocationsEvent,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        let mut got_left = false;
        let mut got_right = false;
        for view in &ev.views {
            if view.device_type != TrackedDeviceType::EyeView.as_i32() || !view.is_valid {
                continue;
            }
            let Some(pose) = decode_tracked_pose_valid(view) else {
                continue;
            };
            match view.sub_index {
                1 => {
                    self.optical.left_view_pose = pose;
                    got_left = true;
                }
                2 => {
                    self.optical.right_view_pose = pose;
                    got_right = true;
                }
                _ => {}
            }
        }
        if got_left && got_right {
            self.optical.flags |= OPTICAL_FLAG_VIEW_LOCATIONS_VALID;
            shm_writer.update_optical_config(session_gen, &self.optical);
            return TrackingIngestOutcome {
                optical_updated: true,
                ..TrackingIngestOutcome::default()
            };
        }
        TrackingIngestOutcome::default()
    }

    fn handle_floor_height(
        &mut self,
        session_gen: u64,
        ev: &UpdateLocalSpaceHeightEvent,
        shm_writer: &Arc<TrackingShmWriter>,
    ) -> TrackingIngestOutcome {
        if ev.floor_height_meters.is_finite() && ev.floor_height_meters.abs() <= 5.0 {
            self.optical.floor_height_meters = ev.floor_height_meters;
            self.optical.flags |= OPTICAL_FLAG_FLOOR_HEIGHT_VALID;
            shm_writer.update_optical_config(session_gen, &self.optical);
            return TrackingIngestOutcome {
                optical_updated: true,
                ..TrackingIngestOutcome::default()
            };
        }
        TrackingIngestOutcome::default()
    }

    fn handle_sync_manager_stats(&mut self, ev: &SyncManagerStatsEvent) -> TrackingIngestOutcome {
        // `SyncManagerStatsEvent.estimated_refresh_hz` (tag 2) 是头显接收滑窗 `avg_fps`，
        // 掉帧或空载时会随 PC 实际推帧率下跌，仅记录供遥测展示，绝不覆写物理刷新周期或驱动 VSync 推前外推。
        if ev.estimated_refresh_hz.is_finite() && (1.0..=240.0).contains(&ev.estimated_refresh_hz) {
            self.reported_refresh_hz = ev.estimated_refresh_hz as f32;
        }
        TrackingIngestOutcome::default()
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

fn wire_vec3_opt(v: Option<WireVec3f>) -> Option<Vec3f> {
    let v = v?;
    if v.x.is_finite() && v.y.is_finite() && v.z.is_finite() {
        Some(Vec3f {
            x: v.x,
            y: v.y,
            z: v.z,
        })
    } else {
        None
    }
}

fn wire_quat_opt(q: Option<WireQuatf>) -> Option<Quatf> {
    let q = q?;
    normalize_quat(Quatf {
        x: q.qx,
        y: q.qy,
        z: q.qz,
        w: q.qw,
    })
}

fn decode_tracked_pose_valid(entry: &TrackedDevicePose) -> Option<Posef> {
    let pos = wire_vec3_opt(entry.position_m)?;
    let ori = wire_quat_opt(entry.orientation_xyzw)?;
    Some(Posef {
        orientation: ori,
        position: pos,
    })
}

fn decode_tracked_motion_state(entry: &TrackedDevicePose) -> Option<MotionPoseState> {
    let pose = decode_tracked_pose_valid(entry)?;
    let mut flags = POSE_FLAGS_TRACKED;
    let mut linear_velocity = Vec3f::default();
    let mut angular_velocity = Vec3f::default();
    if let Some(lin) = entry.linear
        && let Some(v) = wire_vec3_opt(lin.velocity)
    {
        flags |= POSE_FLAG_LINEAR_VELOCITY_VALID;
        linear_velocity = v;
    }
    if let Some(ang) = entry.angular
        && let Some(w) = wire_vec3_opt(ang.velocity)
    {
        flags |= POSE_FLAG_ANGULAR_VELOCITY_VALID;
        angular_velocity = w;
    }
    Some(MotionPoseState {
        pose,
        linear_velocity,
        angular_velocity,
        flags,
    })
}

fn normalize_quat(q: Quatf) -> Option<Quatf> {
    if !q.x.is_finite() || !q.y.is_finite() || !q.z.is_finite() || !q.w.is_finite() {
        return None;
    }
    let norm = (f64::from(q.x).powi(2)
        + f64::from(q.y).powi(2)
        + f64::from(q.z).powi(2)
        + f64::from(q.w).powi(2))
    .sqrt();
    if norm < 1e-6 || !norm.is_finite() {
        return None;
    }
    Some(Quatf {
        x: (f64::from(q.x) / norm) as f32,
        y: (f64::from(q.y) / norm) as f32,
        z: (f64::from(q.z) / norm) as f32,
        w: (f64::from(q.w) / norm) as f32,
    })
}

fn normalize_vec3(v: Vec3f) -> Option<Vec3f> {
    if !v.x.is_finite() || !v.y.is_finite() || !v.z.is_finite() {
        return None;
    }
    let len = (f64::from(v.x).powi(2) + f64::from(v.y).powi(2) + f64::from(v.z).powi(2)).sqrt();
    if len < 1e-6 || !len.is_finite() {
        return None;
    }
    Some(Vec3f {
        x: (f64::from(v.x) / len) as f32,
        y: (f64::from(v.y) / len) as f32,
        z: (f64::from(v.z) / len) as f32,
    })
}

fn vec3_add(a: Vec3f, b: Vec3f) -> Vec3f {
    Vec3f {
        x: a.x + b.x,
        y: a.y + b.y,
        z: a.z + b.z,
    }
}

fn quat_rotate_vec3(q: Quatf, v: Vec3f) -> Vec3f {
    let qx = f64::from(q.x);
    let qy = f64::from(q.y);
    let qz = f64::from(q.z);
    let qw = f64::from(q.w);
    let vx = f64::from(v.x);
    let vy = f64::from(v.y);
    let vz = f64::from(v.z);

    let tx = 2.0 * (qy * vz - qz * vy);
    let ty = 2.0 * (qz * vx - qx * vz);
    let tz = 2.0 * (qx * vy - qy * vx);
    Vec3f {
        x: (vx + qw * tx + (qy * tz - qz * ty)) as f32,
        y: (vy + qw * ty + (qz * tx - qx * tz)) as f32,
        z: (vz + qw * tz + (qx * ty - qy * tx)) as f32,
    }
}

/// 构造将 OpenXR 默认前向 `(0, 0, -1)` 旋转至单位向量 `dir` 的单位四元数。
fn quat_from_neg_z_forward(dir: Vec3f) -> Quatf {
    let dx = f64::from(dir.x);
    let dy = f64::from(dir.y);
    let dz = f64::from(dir.z);
    // dot((0,0,-1), dir) = -dz; cross((0,0,-1), dir) = (dy, -dx, 0)
    let dot = (-dz).clamp(-1.0, 1.0);
    if dot < -0.999_999 {
        return Quatf {
            x: 0.0,
            y: 1.0,
            z: 0.0,
            w: 0.0,
        };
    }
    let s = ((1.0 + dot) * 2.0).sqrt();
    let inv_s = 1.0 / s;
    normalize_quat(Quatf {
        x: (dy * inv_s) as f32,
        y: (-dx * inv_s) as f32,
        z: 0.0,
        w: (0.5 * s) as f32,
    })
    .unwrap_or(Quatf {
        x: 0.0,
        y: 0.0,
        z: 0.0,
        w: 1.0,
    })
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd as _;

    use super::*;
    use pico_protocol::tracking::{
        BinocularGazeData, EYE_COMBINED_TRACKED, EYE_STATUS_FULL_TRACKED, EyeFov, EyeGazeData2D,
        EyeTrackingDataKhr, HandJoint, HandJointVelocity, HandPosef, SingleHandData,
        WireMotionParam,
    };

    #[test]
    fn device_and_hand_velocities_pass_through_native_wire_fields_without_pc_differentiation() {
        let shm = Arc::new(TrackingShmWriter::create("pico-native-vel-test").unwrap());
        let (mut ingestor, _rx) = TrackingIngestor::new();
        let clock_sync = ClockSyncTracker::new();

        // 1) 未携带原生速度时，即便两帧之间位移很大，PC 侧也不做数值差分造速度
        let make_pose_ev = |ts: u64,
                            x: f32,
                            ctrl_lin: Option<WireMotionParam>,
                            ctrl_ang: Option<WireMotionParam>| {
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

        ingestor.ingest_event(1, &make_pose_ev(10_000_000, 0.0, None, None), &clock_sync, &shm);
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
        assert_eq!(no_vel.left_controller.motion.linear_velocity, Vec3f::default());
        assert_eq!(no_vel.left_controller.motion.angular_velocity, Vec3f::default());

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
}
