use std::sync::Arc;

use pico_ipc::shm::{
    EyeFovRad, MotionPoseState, OPTICAL_FLAG_FLOOR_HEIGHT_VALID, OPTICAL_FLAG_FOV_VALID,
    OPTICAL_FLAG_IPD_VALID, OPTICAL_FLAG_VIEW_LOCATIONS_VALID, Posef, Quatf, TrackingShmWriter,
    Vec3f,
};
use pico_protocol::tracking::{
    FovChangedEvent, IpdChangedEvent, SyncManagerStatsEvent, TrackedDevicePose, TrackedDeviceType,
    UpdateLocalSpaceHeightEvent, ViewLocationsEvent, WireQuatf, WireVec3f,
};

use super::{TrackingIngestOutcome, TrackingIngestor};

const POSE_FLAG_ORIENTATION_VALID: u32 = 1 << 0;
const POSE_FLAG_POSITION_VALID: u32 = 1 << 1;
const POSE_FLAG_ORIENTATION_TRACKED: u32 = 1 << 2;
const POSE_FLAG_POSITION_TRACKED: u32 = 1 << 3;
pub(super) const POSE_FLAG_LINEAR_VELOCITY_VALID: u32 = 1 << 4;
pub(super) const POSE_FLAG_ANGULAR_VELOCITY_VALID: u32 = 1 << 5;

pub(super) const POSE_FLAGS_TRACKED: u32 = POSE_FLAG_ORIENTATION_VALID
    | POSE_FLAG_POSITION_VALID
    | POSE_FLAG_ORIENTATION_TRACKED
    | POSE_FLAG_POSITION_TRACKED;

impl TrackingIngestor {
    pub(super) fn handle_fov_changed(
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

    pub(super) fn handle_ipd_changed(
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

    pub(super) fn handle_view_locations(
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

    pub(super) fn handle_floor_height(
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

    pub(super) fn handle_sync_manager_stats(
        &mut self,
        ev: &SyncManagerStatsEvent,
    ) -> TrackingIngestOutcome {
        // `SyncManagerStatsEvent.estimated_refresh_hz` (tag 2) 是头显接收滑窗 `avg_fps`，
        // 掉帧或空载时会随 PC 实际推帧率下跌，仅记录供遥测展示，绝不覆写物理刷新周期或驱动 VSync 推前外推。
        if ev.estimated_refresh_hz.is_finite() && (1.0..=240.0).contains(&ev.estimated_refresh_hz) {
            self.reported_refresh_hz = ev.estimated_refresh_hz as f32;
        }
        TrackingIngestOutcome::default()
    }
}

pub(super) fn wire_vec3_opt(v: Option<WireVec3f>) -> Option<Vec3f> {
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

pub(super) fn wire_quat_opt(q: Option<WireQuatf>) -> Option<Quatf> {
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

pub(super) fn decode_tracked_motion_state(entry: &TrackedDevicePose) -> Option<MotionPoseState> {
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

pub(super) fn normalize_vec3(v: Vec3f) -> Option<Vec3f> {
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

pub(super) fn vec3_add(a: Vec3f, b: Vec3f) -> Vec3f {
    Vec3f {
        x: a.x + b.x,
        y: a.y + b.y,
        z: a.z + b.z,
    }
}

pub(super) fn quat_rotate_vec3(q: Quatf, v: Vec3f) -> Vec3f {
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
pub(super) fn quat_from_neg_z_forward(dir: Vec3f) -> Quatf {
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
