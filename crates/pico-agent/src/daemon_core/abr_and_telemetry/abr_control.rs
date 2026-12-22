use std::collections::BTreeMap;

use pico_ipc::control::ActiveStreamingMode;
use pico_ipc::time::MonotonicNs;
use pico_protocol::media::{
    compute_auto_rate_panel_qos_ratio, compute_auto_rate_panel_qos_ratio_for_kbps,
};

use crate::abr::{AbrConfig, AbrController, AbrDecision, AbrSignalSample};
use crate::connection_slot::ConnectionSlot;
use crate::daemon_core::DaemonCore;
use crate::protocol_session::ActiveTransportHandle;

impl DaemonCore {
    /// 按当前活跃串流状态与已协商头显下行音频通道启停双向 PipeWire 音频流（直连 `media_tx`，不再每包穿过 `DaemonCore`）。
    pub(in crate::daemon_core) fn sync_audio_streaming_activation(&mut self) {
        let target = match (&self.connection, &self.active_transport) {
            (ConnectionSlot::Authorized { conn_id, session }, Some(transport))
                if session.wireless.active_mode != ActiveStreamingMode::Idle =>
            {
                if tokio::runtime::Handle::try_current().is_ok() {
                    match (
                        session.wireless.hmd_audio_downlink_channel,
                        transport.clone_media_sender(),
                    ) {
                        (Some(ch), Some(media_tx)) => Some((
                            *conn_id,
                            session.media_generation(),
                            transport.current_media_epoch(),
                            ch,
                            media_tx,
                        )),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        self.audio_bridge.set_direct_media_streaming(target);
    }

    /// 按当前活跃串流模式计算 ABR 用户/协商码率上限（kbps）。
    pub(in crate::daemon_core) fn current_abr_ceiling_kbps(&self) -> u32 {
        let Some(session) = self.authorized_session() else {
            return 0;
        };
        match session.wireless.active_mode {
            ActiveStreamingMode::Idle => 0,
            ActiveStreamingMode::Desktop => session
                .wireless
                .desktop_tracks
                .iter()
                .map(|t| t.bitrate_kbps)
                .sum::<u32>()
                .max(1_000),
            ActiveStreamingMode::VrStereo => self
                .vr_encode_config
                .per_eye_bitrate_kbps()
                .saturating_mul(2)
                .max(4_000),
        }
    }

    /// 在起流或切模式时初始化/重置 ABR 控制器上下限与网络基线。
    ///
    /// 对齐官方 `PICO Streaming Service.exe`：ABR 自动码率仅用于 VR 游戏串流（受 `game_auto_bitrate` 控制）；
    /// 桌面串流固定关闭 ABR，保持每路显示器协商码率不变。
    pub(in crate::daemon_core) fn reset_abr_for_active_mode(&mut self) {
        let ceiling = self.current_abr_ceiling_kbps();
        let dropped_baseline = self
            .active_transport
            .as_ref()
            .map_or(0, |t| t.snapshot_send_queue().total_dropped_frames);
        let vr_enabled = self.config_store.streaming.game_auto_bitrate;
        if let Some(session) = self.authorized_session_mut() {
            session.wireless.abr_last_dropped_frames = dropped_baseline;
            session.wireless.abr_last_window_loss_ratio = 0.0;
            match session.wireless.active_mode {
                ActiveStreamingMode::Idle => {
                    session
                        .wireless
                        .abr
                        .configure(false, 60_000, AbrConfig::for_vr());
                }
                ActiveStreamingMode::Desktop => {
                    session
                        .wireless
                        .abr
                        .configure(false, ceiling, AbrConfig::for_desktop());
                }
                ActiveStreamingMode::VrStereo => {
                    session
                        .wireless
                        .abr
                        .configure(vr_enabled, ceiling, AbrConfig::for_vr());
                }
            }
        }
        self.sync_abr_telemetry_fields();
    }

    pub(in crate::daemon_core) fn desktop_track_scaled_bitrate_kbps(
        &self,
        track_bitrate_kbps: u32,
        target_total_kbps: u32,
    ) -> u32 {
        let ceiling_total: u64 = self.authorized_session().map_or(1, |session| {
            session
                .wireless
                .desktop_tracks
                .iter()
                .map(|t| u64::from(t.bitrate_kbps))
                .sum::<u64>()
                .max(1)
        });
        ((u64::from(track_bitrate_kbps).saturating_mul(u64::from(target_total_kbps)))
            / ceiling_total)
            .max(500)
            .min(u64::from(u32::MAX)) as u32
    }

    /// 返回当前所有活跃桌面编码工作线程已实际应用的目标码率（kbps，供诊断与回归测试查询）。
    pub fn active_desktop_worker_bitrates_kbps(&self) -> BTreeMap<String, u32> {
        let Some(session) = self.authorized_session() else {
            return BTreeMap::new();
        };
        session
            .wireless
            .desktop_workers
            .iter()
            .map(|(did, worker)| (did.clone(), worker.applied_bitrate_kbps()))
            .collect()
    }

    /// 将最新 ABR 决策码率在线下发至活跃视频编码器（桌面按各轨权重比例缩放，VR 双目均分）。
    pub(in crate::daemon_core) fn apply_abr_target_bitrate_online(
        &mut self,
        target_total_kbps: u32,
    ) {
        let Some(mode) = self.authorized_session().map(|s| s.wireless.active_mode) else {
            return;
        };
        match mode {
            ActiveStreamingMode::Idle => {}
            ActiveStreamingMode::Desktop => {
                let updates: Vec<(String, u32)> = self
                    .authorized_session()
                    .map(|s| {
                        s.wireless
                            .desktop_tracks
                            .iter()
                            .map(|t| {
                                (
                                    t.display_id.clone(),
                                    self.desktop_track_scaled_bitrate_kbps(
                                        t.bitrate_kbps,
                                        target_total_kbps,
                                    ),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(session) = self.authorized_session() {
                    for (did, scaled) in updates {
                        if let Some(worker) = session.wireless.desktop_workers.get(&did) {
                            worker.update_bitrate(scaled);
                        }
                    }
                }
            }
            ActiveStreamingMode::VrStereo => {
                if let Some(worker) = self
                    .authorized_session()
                    .and_then(|s| s.wireless.vr_worker.as_ref())
                {
                    worker.update_total_bitrate_kbps(target_total_kbps);
                }
            }
        }
    }

    pub(in crate::daemon_core) fn sync_abr_telemetry_fields(&mut self) {
        let total_bitrate_mbps = self.vr_encode_config.total_bitrate_mbps;
        let Some(session) = self.authorized_session_mut() else {
            return;
        };
        if session.wireless.active_mode == ActiveStreamingMode::Idle {
            session.wireless.streaming_telemetry.abr_active = false;
            session
                .wireless
                .streaming_telemetry
                .abr_ceiling_bitrate_kbps = 0;
            session.wireless.streaming_telemetry.abr_qos_ratio = 0.0;
            return;
        }
        let target_kbps = session.wireless.abr.target_kbps();
        let abr_active = session.wireless.abr.is_active();
        let ceiling_kbps = session.wireless.abr.ceiling_kbps();
        let qos_ratio = match session.wireless.active_mode {
            ActiveStreamingMode::Desktop => compute_auto_rate_panel_qos_ratio_for_kbps(
                session.wireless.last_qos_rx_kbps,
                ceiling_kbps,
            ),
            ActiveStreamingMode::VrStereo => compute_auto_rate_panel_qos_ratio(
                session.wireless.last_qos_rx_kbps,
                total_bitrate_mbps,
            ),
            ActiveStreamingMode::Idle => 0.0,
        };
        let st = &mut session.wireless.streaming_telemetry;
        st.target_bitrate_kbps = target_kbps;
        st.abr_active = abr_active;
        st.abr_ceiling_bitrate_kbps = ceiling_kbps;
        st.abr_qos_ratio = qos_ratio;
    }

    /// 串流期间用户动态修改「自动码率」开关或 VR/桌面码率上限时，立即刷新 ABR 状态并在线同步编码器。
    pub(in crate::daemon_core) fn sync_abr_settings_and_apply(&mut self) {
        let new_ceiling = self.current_abr_ceiling_kbps();
        let vr_enabled = self.config_store.streaming.game_auto_bitrate;
        let Some((
            mode,
            effective_enabled,
            prev_active,
            prev_target,
            prev_ceiling,
            next_target,
            next_active,
        )) = self.authorized_session_mut().and_then(|session| {
            if session.wireless.active_mode == ActiveStreamingMode::Idle {
                return None;
            }
            let effective_enabled =
                session.wireless.active_mode == ActiveStreamingMode::VrStereo && vr_enabled;
            let prev_active = session.wireless.abr.is_active();
            let prev_target = session.wireless.abr.target_kbps();
            let prev_ceiling = session.wireless.abr.ceiling_kbps();
            let _ = session.wireless.abr.set_enabled(effective_enabled);
            let _ = session.wireless.abr.set_ceiling_kbps(new_ceiling);
            let next_target = session.wireless.abr.target_kbps();
            let next_active = session.wireless.abr.is_active();
            Some((
                session.wireless.active_mode,
                effective_enabled,
                prev_active,
                prev_target,
                prev_ceiling,
                next_target,
                next_active,
            ))
        })
        else {
            return;
        };
        if next_target != prev_target {
            self.apply_abr_target_bitrate_online(next_target);
            tracing::info!(
                target: super::LOG_TARGET,
                ?mode,
                enabled = effective_enabled,
                ceiling_kbps = new_ceiling,
                target_kbps = next_target,
                "updated ABR target bitrate after streaming settings change"
            );
        }
        self.sync_abr_telemetry_fields();
        if next_target != prev_target || next_active != prev_active || new_ceiling != prev_ceiling {
            self.push_streaming_telemetry();
            if mode == ActiveStreamingMode::VrStereo
                && (next_target != prev_target || next_active != prev_active)
            {
                self.maybe_send_auto_rate_panel();
            }
        }
    }

    /// 以显式链路与队列信号评估 ABR，并在线同步活跃视频编码器、头显 `autoRatePanel` 与遥测快照（生产与确定性测试共用）。
    pub fn evaluate_abr_with_sample(&mut self, sample: AbrSignalSample) -> AbrDecision {
        let Some((mode, prev_active, decision)) = self.authorized_session_mut().map(|session| {
            let prev_active = session.wireless.abr.is_active();
            let decision = session.wireless.abr.evaluate(sample);
            (session.wireless.active_mode, prev_active, decision)
        }) else {
            let mut fallback = AbrController::default();
            return fallback.evaluate(sample);
        };
        if mode != ActiveStreamingMode::Idle {
            if decision.changed {
                self.apply_abr_target_bitrate_online(decision.target_bitrate_kbps);
                tracing::info!(
                    target: super::LOG_TARGET,
                    ?mode,
                    reason = ?decision.reason,
                    active = decision.active,
                    target_kbps = decision.target_bitrate_kbps,
                    ceiling_kbps = decision.ceiling_bitrate_kbps,
                    "ABR adjusted video target bitrate online"
                );
            }
            self.sync_abr_telemetry_fields();
            if decision.changed || prev_active != decision.active {
                self.push_streaming_telemetry();
                if mode == ActiveStreamingMode::VrStereo {
                    self.maybe_send_auto_rate_panel();
                } else {
                    self.publish_state_snapshot();
                }
            }
        }
        decision
    }

    pub(in crate::daemon_core) fn evaluate_abr_from_transport(
        &mut self,
        rtt_us: Option<u64>,
        window_loss_ratio: f32,
    ) {
        let queue_snap = self
            .active_transport
            .as_ref()
            .map_or_default(ActiveTransportHandle::snapshot_send_queue);
        let Some(dropped_delta) = self.authorized_session_mut().and_then(|session| {
            // 仅 VR 双目串流参与 ABR 自动降码率，桌面模式不降码率
            if session.wireless.active_mode != ActiveStreamingMode::VrStereo {
                return None;
            }
            let delta = queue_snap
                .total_dropped_frames
                .saturating_sub(session.wireless.abr_last_dropped_frames);
            session.wireless.abr_last_dropped_frames = queue_snap.total_dropped_frames;
            Some(delta)
        }) else {
            return;
        };
        let now_ms = MonotonicNs::now_non_negative_us() / 1_000;
        let sample = AbrSignalSample {
            now_ms,
            rtt_us,
            window_loss_ratio,
            queue_depth: queue_snap.depth,
            queue_capacity: queue_snap.capacity,
            queue_dropped_delta: dropped_delta,
            queue_wait_ms: queue_snap.max_wait_ms,
        };
        let _ = self.evaluate_abr_with_sample(sample);
    }
}
