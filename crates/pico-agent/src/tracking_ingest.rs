//! 阶段 2 `Ch 0x04`（`0x20 0xC9`）90 Hz 高频追踪、眼追、26 关节手势、52 维面捕、
//! 动态光学与 VSync 同步接入模块。
//!
//! - 由 `DaemonCore` 单任务独占持有（零内部 `Mutex`），严格受 `MediaSessionGate` 世代门控；
//! - 将实时位姿、眼追、26 关节手势、52 维面捕写入 `PICOTRK2` 高频位姿槽，
//!   将 `FovChangedEvent`（原生 OpenXR 弧度）、`IpdChangedEvent`、`ViewLocationsEvent`、
//!   `UpdateLocalSpaceHeightEvent` 写入独立的 `OpticalShmSlot`；
//! - 同步维护 [`VrRenderPoseSnapshot`] 供 VR 双目视频编码器回填 60B 包头（`+q`、位置、逐眼注视点、头显单调时钟 ns）。

mod optical_and_math;
mod pose_and_biometrics;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use pico_ipc::shm::{OpticalConfigData, PoseFrameData, TrackingShmWriter};
use pico_ipc::time::MonotonicNs;
pub use pico_protocol::media::{FOVEATION_UV_MAX, FOVEATION_UV_MIN};
use pico_protocol::tracking::{SessionControlEvent, decode_session_control_event};
use tokio::sync::watch;

use crate::protocol_session::ClockSyncTracker;

#[cfg(test)]
use self::optical_and_math::{
    POSE_FLAG_ANGULAR_VELOCITY_VALID, POSE_FLAG_LINEAR_VELOCITY_VALID, POSE_FLAGS_TRACKED,
};
#[cfg(test)]
use pico_ipc::shm::{Quatf, Vec3f};
#[cfg(test)]
use pico_protocol::tracking::{
    DevicePoseEvent, EYE_STATUS_CLOSED_OR_LOST, EyeTrackingDataEvent, FovChangedEvent,
    HandJointLocationsEvent, SyncManagerStatsEvent, TrackedDevicePose, TrackedDeviceType,
    WireQuatf, WireVec3f,
};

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
    pub(super) current_pose: PoseFrameData,
    pub(super) has_hmd_pose: bool,
    pub(super) aligned_timestamps: AlignedTrackingTimestamps,
    pub(super) optical: OpticalConfigData,
    pub(super) held_left_foveation_uv: [f32; 2],
    pub(super) held_right_foveation_uv: [f32; 2],
    pub(super) vr_pose: VrRenderPoseSnapshot,
    pub(super) vr_pose_tx: watch::Sender<VrRenderPoseSnapshot>,
    pub(super) pose_arrival_instants: VecDeque<Instant>,
    pub(super) reported_refresh_hz: f32,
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
}

#[cfg(test)]
mod tests;
