use pico_ipc::control::{
    ControlCommand, DaemonStateView, HostConnectPolicyView, MAX_VR_BITRATE_STANDARD_MBPS,
    StreamingSettings, clamp_desktop_mipmap_bias, controller_sensitivity_ui_to_wire,
    gamma_ui_to_wire, gamma_wire_to_ui, sharpen_ui_pct_to_wire,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditableConnectPolicy {
    pub confirm_wireless_connect: bool,
    pub auto_connect: bool,
    pub auto_km_reverse_control: bool,
}

impl From<&HostConnectPolicyView> for EditableConnectPolicy {
    fn from(view: &HostConnectPolicyView) -> Self {
        Self {
            confirm_wireless_connect: view.confirm_wireless_connect,
            auto_connect: view.auto_connect,
            auto_km_reverse_control: view.auto_km_reverse_control,
        }
    }
}

impl EditableConnectPolicy {
    pub fn to_command(&self) -> ControlCommand {
        ControlCommand::UpdateConnectPolicy {
            confirm_wireless_connect: self.confirm_wireless_connect,
            auto_connect: self.auto_connect,
            auto_km_reverse_control: self.auto_km_reverse_control,
        }
    }
}

/// 码率滑块停止拖动 `500ms` 后的风险警示检查结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitrateWarningOutcome {
    None,
    HighBitrate {
        bitrate_mbps: u16,
        recommended_mbps: u16,
    },
    UltraBitrate {
        bitrate_mbps: u16,
    },
}

/// `SettingsFormState` 单字段防抖/在途位掩码（0..25 为 `StreamingSettings`，25..28 为 `EditableConnectPolicy`）。
const FIELD_DESKTOP_SHARPEN: u32 = 1 << 0;
const FIELD_DESKTOP_MIPMAP: u32 = 1 << 1;
const FIELD_GAME_BITRATE: u32 = 1 << 5;
const FIELD_GAME_SHARPEN: u32 = 1 << 9;
const FIELD_GAME_GAMMA_UI: u32 = 1 << 11;
const FIELD_GAME_COLOR_MODE: u32 = 1 << 12;
const FIELD_GAME_SENSITIVITY: u32 = 1 << 18;
const FIELD_AUDIO_MIC_VOLUME: u32 = 1 << 23;

const FIELD_POLICY_CONFIRM_WIRELESS: u32 = 1 << 25;
const FIELD_POLICY_AUTO_CONNECT: u32 = 1 << 26;
const FIELD_POLICY_AUTO_KM: u32 = 1 << 27;

macro_rules! streaming_field_ops {
    (
        eq: [ $( ($bit:expr, $field:ident) ),* $(,)? ],
        f64: [ $( ($fbit:expr, $ffield:ident) ),* $(,)? ]
    ) => {
        fn diff_streaming_mask(a: &StreamingSettings, b: &StreamingSettings) -> u32 {
            let mut m = 0u32;
            $( if a.$field != b.$field { m |= 1u32 << $bit; } )*
            $( if (a.$ffield - b.$ffield).abs() > 1e-9 { m |= 1u32 << $fbit; } )*
            m
        }

        fn copy_unlocked_streaming_fields(
            dst: &mut StreamingSettings,
            src: &StreamingSettings,
            locked_mask: u32,
        ) {
            $( if locked_mask & (1u32 << $bit) == 0 { dst.$field = src.$field.clone(); } )*
            $( if locked_mask & (1u32 << $fbit) == 0 { dst.$ffield = src.$ffield; } )*
        }
    };
}

streaming_field_ops!(
    eq: [
        (0, desktop_sharpen_pct),
        (2, desktop_clipboard),
        (3, game_performance_panel),
        (4, game_resolution),
        (5, game_bitrate),
        (6, game_codec),
        (7, game_frame_buffer),
        (8, game_asw),
        (9, game_sharpen_pct),
        (10, game_super_resolution),
        (12, game_color_mode),
        (13, developer_mode),
        (14, alpha_enabled),
        (15, depth_enabled),
        (16, vst_chroma_key),
        (17, game_hand_tracking),
        (18, game_controller_sensitivity_pct),
        (19, game_face_tracking),
        (20, game_auto_bitrate),
        (21, audio_desktop_spatial_enabled),
        (22, audio_mic_enabled),
        (23, audio_mic_volume_pct),
        (24, audio_output),
    ],
    f64: [
        (1, desktop_mipmap_bias),
        (11, game_gamma_ui),
    ]
);

fn diff_policy_mask(a: &EditableConnectPolicy, b: &EditableConnectPolicy) -> u32 {
    let mut m = 0u32;
    if a.confirm_wireless_connect != b.confirm_wireless_connect {
        m |= FIELD_POLICY_CONFIRM_WIRELESS;
    }
    if a.auto_connect != b.auto_connect {
        m |= FIELD_POLICY_AUTO_CONNECT;
    }
    if a.auto_km_reverse_control != b.auto_km_reverse_control {
        m |= FIELD_POLICY_AUTO_KM;
    }
    m
}

fn copy_unlocked_policy_fields(
    dst: &mut EditableConnectPolicy,
    src: &EditableConnectPolicy,
    locked_mask: u32,
) {
    if locked_mask & FIELD_POLICY_CONFIRM_WIRELESS == 0 {
        dst.confirm_wireless_connect = src.confirm_wireless_connect;
    }
    if locked_mask & FIELD_POLICY_AUTO_CONNECT == 0 {
        dst.auto_connect = src.auto_connect;
    }
    if locked_mask & FIELD_POLICY_AUTO_KM == 0 {
        dst.auto_km_reverse_control = src.auto_km_reverse_control;
    }
}

fn reconcile_coupled_streaming_fields(draft: &mut StreamingSettings, locked_mask: u32) {
    if locked_mask & FIELD_GAME_COLOR_MODE != 0
        && draft.game_color_mode == pico_ipc::control::ColorMode::None
    {
        draft.game_gamma_ui = pico_ipc::control::COLOR_MODE_NONE_LINKED_UI_GAMMA;
    }
    draft
        .game_bitrate
        .clamp_for(draft.game_resolution, draft.game_codec);
}

/// 原生即改即发 + 滑块防抖自动下发设置状态机（彻底移除底部手动保存/放弃栏）。
///
/// - 所有 `Switch` 与 `Select/Popover` 变更后立即校验并输出 `ControlCommand` 下发；
/// - 所有连续 `Slider` / 数值输入与色彩拾取参数更新本地显示并递增防抖序号，定时器到期后自动下发；
/// - `sync_from_daemon` 按单字段合并：仅保留当前处于防抖或在途写请求中的字段草稿，其余字段实时合入后台新快照；
/// - 所有数值校验与线缆换算 100% 复用 `pico_ipc::control` 导出纯函数。
#[derive(Clone, Debug)]
pub struct SettingsFormState {
    pub draft_streaming: StreamingSettings,
    pub draft_policy: EditableConnectPolicy,
    pub committed_streaming: StreamingSettings,
    pub committed_policy: EditableConnectPolicy,
    clean_streaming: StreamingSettings,
    debounced_mask: u32,
    staged_write_mask: u32,
    next_write_id: u64,
    in_flight_masks: Vec<(u64, u32)>,
    field_applied_write_id: [u64; 28],
    pub pending_debounce_seq: Option<u64>,
    next_debounce_seq: u64,
    pub in_flight_writes: u32,
    bitrate_warning_seq: u64,
    pub warned_high_bitrate_session: bool,
    pub warned_ultra_bitrate_session: bool,
    pub validation_error: Option<String>,
    pub submit_feedback: Option<Result<String, String>>,
}

impl Default for SettingsFormState {
    fn default() -> Self {
        let initial = DaemonStateView::default();
        Self::from_daemon_state(&initial)
    }
}

impl SettingsFormState {
    pub fn from_daemon_state(state: &DaemonStateView) -> Self {
        let policy = EditableConnectPolicy::from(&state.connect_policy);
        Self {
            draft_streaming: state.streaming_settings.clone(),
            draft_policy: policy.clone(),
            committed_streaming: state.streaming_settings.clone(),
            committed_policy: policy,
            clean_streaming: state.streaming_settings.clone(),
            debounced_mask: 0,
            staged_write_mask: 0,
            next_write_id: 0,
            in_flight_masks: Vec::new(),
            field_applied_write_id: [0; 28],
            pending_debounce_seq: None,
            next_debounce_seq: 0,
            in_flight_writes: 0,
            bitrate_warning_seq: 0,
            warned_high_bitrate_session: false,
            warned_ultra_bitrate_session: false,
            validation_error: None,
            submit_feedback: None,
        }
    }

    pub fn has_pending_sync(&self) -> bool {
        self.pending_debounce_seq.is_some() || self.in_flight_writes > 0
    }

    fn in_flight_mask_union(&self) -> u32 {
        self.in_flight_masks
            .iter()
            .fold(0u32, |acc, &(_, m)| acc | m)
    }

    fn newer_in_flight_mask(&self, write_id: u64) -> u32 {
        self.in_flight_masks
            .iter()
            .filter(|&&(wid, _)| wid > write_id)
            .fold(0u32, |acc, &(_, m)| acc | m)
    }

    fn superseded_completed_mask(&self, write_id: u64) -> u32 {
        let mut mask = 0u32;
        for (bit, &applied_wid) in self.field_applied_write_id.iter().enumerate() {
            if applied_wid >= write_id {
                mask |= 1u32 << bit;
            }
        }
        mask
    }

    fn filter_and_record_completed_mask(&mut self, write_id: Option<u64>, raw_mask: u32) -> u32 {
        let Some(id) = write_id else {
            return raw_mask;
        };
        let excluded = self.newer_in_flight_mask(id) | self.superseded_completed_mask(id);
        let effective = raw_mask & !excluded;
        for (bit, slot) in self.field_applied_write_id.iter_mut().enumerate() {
            if (effective & (1u32 << bit)) != 0 {
                *slot = id;
            }
        }
        effective
    }

    fn locked_mask(&self) -> u32 {
        let active_debounce = if self.pending_debounce_seq.is_some() {
            self.debounced_mask
        } else {
            0
        };
        active_debounce | self.in_flight_mask_union()
    }

    /// 收到后台新快照时更新已提交基线，并按单字段合并未处于防抖或在途写请求中的字段。
    pub fn sync_from_daemon(&mut self, state: &DaemonStateView) {
        if self.pending_debounce_seq.is_none() {
            self.debounced_mask = 0;
        }
        let remote_policy = EditableConnectPolicy::from(&state.connect_policy);
        self.committed_streaming = state.streaming_settings.clone();
        self.committed_policy = remote_policy.clone();

        let locked = self.locked_mask();
        copy_unlocked_streaming_fields(
            &mut self.draft_streaming,
            &state.streaming_settings,
            locked,
        );
        copy_unlocked_streaming_fields(
            &mut self.clean_streaming,
            &state.streaming_settings,
            locked,
        );
        reconcile_coupled_streaming_fields(&mut self.draft_streaming, locked);
        reconcile_coupled_streaming_fields(&mut self.clean_streaming, locked);
        copy_unlocked_policy_fields(&mut self.draft_policy, &remote_policy, locked);
        if locked == 0 {
            self.validation_error = None;
        }
    }

    pub fn begin_tracked_write(&mut self) -> u64 {
        self.next_write_id = self.next_write_id.saturating_add(1);
        let id = self.next_write_id;
        let mut mask = std::mem::take(&mut self.staged_write_mask);
        if mask == 0 {
            mask = diff_streaming_mask(&self.committed_streaming, &self.draft_streaming)
                | diff_policy_mask(&self.committed_policy, &self.draft_policy);
        }
        self.in_flight_masks.push((id, mask));
        self.in_flight_writes = self.in_flight_writes.saturating_add(1);
        id
    }

    pub fn begin_write(&mut self) {
        let _ = self.begin_tracked_write();
    }

    fn take_in_flight_mask(&mut self, write_id: Option<u64>) -> u32 {
        self.in_flight_writes = self.in_flight_writes.saturating_sub(1);
        if let Some(id) = write_id
            && let Some(pos) = self.in_flight_masks.iter().position(|&(wid, _)| wid == id)
        {
            return self.in_flight_masks.remove(pos).1;
        }
        if !self.in_flight_masks.is_empty() {
            self.in_flight_masks.remove(0).1
        } else {
            !0u32
        }
    }

    fn finish_streaming_ok(&mut self, write_id: Option<u64>, applied: StreamingSettings) {
        let raw_mask = self.take_in_flight_mask(write_id);
        let mask = self.filter_and_record_completed_mask(write_id, raw_mask);
        copy_unlocked_streaming_fields(&mut self.committed_streaming, &applied, !mask);
        self.validation_error = None;
        self.submit_feedback = None;
    }

    pub fn finish_tracked_streaming_write_ok(&mut self, write_id: u64, applied: StreamingSettings) {
        self.finish_streaming_ok(Some(write_id), applied);
    }

    pub fn finish_streaming_write_ok(&mut self, applied: StreamingSettings) {
        self.finish_streaming_ok(None, applied);
    }

    fn finish_policy_ok(&mut self, write_id: Option<u64>, applied: EditableConnectPolicy) {
        let raw_mask = self.take_in_flight_mask(write_id);
        let mask = self.filter_and_record_completed_mask(write_id, raw_mask);
        copy_unlocked_policy_fields(&mut self.committed_policy, &applied, !mask);
        self.validation_error = None;
        self.submit_feedback = None;
    }

    pub fn finish_tracked_policy_write_ok(
        &mut self,
        write_id: u64,
        applied: EditableConnectPolicy,
    ) {
        self.finish_policy_ok(Some(write_id), applied);
    }

    pub fn finish_policy_write_ok(&mut self, applied: EditableConnectPolicy) {
        self.finish_policy_ok(None, applied);
    }

    pub fn finish_tracked_write_err(
        &mut self,
        write_id: u64,
        err: impl Into<String>,
        rollback_to_committed: bool,
    ) {
        let mask = self.take_in_flight_mask(Some(write_id));
        let superseded = self.superseded_completed_mask(write_id);
        self.rollback_failed_write_mask(mask & !superseded, rollback_to_committed, err.into());
    }

    pub fn finish_write_err(&mut self, err: impl Into<String>, rollback_to_committed: bool) {
        let mask = self.take_in_flight_mask(None);
        self.rollback_failed_write_mask(mask, rollback_to_committed, err.into());
    }

    fn rollback_failed_write_mask(&mut self, mask: u32, rollback_to_committed: bool, err: String) {
        if rollback_to_committed {
            let still_locked = self.locked_mask();
            let rollback_mask = mask & !still_locked;
            for dst in [&mut self.draft_streaming, &mut self.clean_streaming] {
                copy_unlocked_streaming_fields(dst, &self.committed_streaming, !rollback_mask);
                reconcile_coupled_streaming_fields(dst, still_locked);
            }
            copy_unlocked_policy_fields(
                &mut self.draft_policy,
                &self.committed_policy,
                !rollback_mask,
            );
        }
        self.submit_feedback = Some(Err(err));
    }

    /// 立即修改串流参数并生成下发命令（用于 Switch / Popover 下拉 / 重置按钮）。
    pub fn apply_streaming_immediate<F>(
        &mut self,
        mutate: F,
    ) -> Result<Option<ControlCommand>, String>
    where
        F: FnOnce(&mut StreamingSettings),
    {
        let mut candidate = self.draft_streaming.clone();
        mutate(&mut candidate);
        candidate.validate().map_err(|e| {
            let msg = e.to_string();
            self.validation_error = Some(msg.clone());
            msg
        })?;
        self.validation_error = None;
        let mut touched = diff_streaming_mask(&self.draft_streaming, &candidate)
            | std::mem::take(&mut self.debounced_mask);
        if touched & FIELD_GAME_COLOR_MODE != 0
            && candidate.game_color_mode == pico_ipc::control::ColorMode::None
        {
            touched |= FIELD_GAME_GAMMA_UI;
        }
        self.draft_streaming = candidate.clone();
        self.clean_streaming = candidate.clone();
        // 立即提交将涵盖此前尚未触发的防抖修改，避免过期防抖重发旧值
        self.pending_debounce_seq = None;
        let in_flight_overlap = (self.in_flight_mask_union() & touched) != 0;
        if self.draft_streaming == self.committed_streaming && !in_flight_overlap {
            self.staged_write_mask = 0;
            Ok(None)
        } else {
            self.staged_write_mask = touched;
            Ok(Some(ControlCommand::UpdateStreamingSettings(candidate)))
        }
    }

    /// 立即修改连接策略并生成下发命令。
    pub fn apply_policy_immediate<F>(&mut self, mutate: F) -> Option<ControlCommand>
    where
        F: FnOnce(&mut EditableConnectPolicy),
    {
        let before = self.draft_policy.clone();
        mutate(&mut self.draft_policy);
        let touched = diff_policy_mask(&before, &self.draft_policy);
        let in_flight_overlap = (self.in_flight_mask_union() & touched) != 0;
        if self.draft_policy == self.committed_policy && !in_flight_overlap {
            self.staged_write_mask = 0;
            None
        } else {
            self.staged_write_mask = touched;
            Some(self.draft_policy.to_command())
        }
    }

    /// 登记一次连续滑块/数值防抖下发，返回唯一防抖序号。
    pub fn schedule_debounced_streaming(&mut self) -> u64 {
        let newly_dirty = diff_streaming_mask(&self.clean_streaming, &self.draft_streaming);
        if newly_dirty != 0 {
            self.debounced_mask |= newly_dirty;
            self.clean_streaming = self.draft_streaming.clone();
        } else if self.debounced_mask == 0 {
            self.debounced_mask |=
                diff_streaming_mask(&self.committed_streaming, &self.draft_streaming);
        }
        self.next_debounce_seq = self.next_debounce_seq.saturating_add(1);
        let seq = self.next_debounce_seq;
        self.pending_debounce_seq = Some(seq);
        seq
    }

    /// 防抖定时器到期时调用：仅当 `seq` 仍为最新序号且相对已提交基线有变化（或与在途请求重叠）时才产出下发命令。
    pub fn consume_debounced_streaming(
        &mut self,
        seq: u64,
    ) -> Result<Option<ControlCommand>, String> {
        if self.pending_debounce_seq != Some(seq) {
            return Ok(None);
        }
        self.pending_debounce_seq = None;
        let touched = std::mem::take(&mut self.debounced_mask);
        self.draft_streaming.validate().map_err(|e| {
            let msg = e.to_string();
            self.validation_error = Some(msg.clone());
            msg
        })?;
        self.validation_error = None;
        let in_flight_overlap = (self.in_flight_mask_union() & touched) != 0;
        if self.draft_streaming == self.committed_streaming && !in_flight_overlap {
            self.staged_write_mask = 0;
            Ok(None)
        } else {
            self.staged_write_mask = touched;
            Ok(Some(ControlCommand::UpdateStreamingSettings(
                self.draft_streaming.clone(),
            )))
        }
    }

    /// 登记码率停止拖动 500ms 后的风险提示检查序号。
    pub fn schedule_bitrate_warning_check(&mut self) -> u64 {
        self.bitrate_warning_seq = self.bitrate_warning_seq.saturating_add(1);
        self.bitrate_warning_seq
    }

    /// 停止拖动 500ms 后触发：若仍为最新序号且首次进入高码率 `(推荐码率, 600]` 或超高码率 `> 600`，返回对应提示。
    pub fn evaluate_bitrate_warning_if_latest(&mut self, seq: u64) -> BitrateWarningOutcome {
        if self.bitrate_warning_seq != seq {
            return BitrateWarningOutcome::None;
        }
        let val = self.draft_streaming.active_game_bitrate_mbps();
        let rec = self.draft_streaming.game_resolution.default_bitrate_mbps();
        if val > MAX_VR_BITRATE_STANDARD_MBPS {
            if !self.warned_ultra_bitrate_session {
                self.warned_ultra_bitrate_session = true;
                return BitrateWarningOutcome::UltraBitrate { bitrate_mbps: val };
            }
        } else if val > rec && !self.warned_high_bitrate_session {
            self.warned_high_bitrate_session = true;
            return BitrateWarningOutcome::HighBitrate {
                bitrate_mbps: val,
                recommended_mbps: rec,
            };
        }
        BitrateWarningOutcome::None
    }

    pub fn set_desktop_sharpen_pct(&mut self, pct: u8) -> Result<f64, String> {
        let wire = sharpen_ui_pct_to_wire(pct).map_err(|e| e.to_string())?;
        self.draft_streaming.desktop_sharpen_pct = pct;
        self.clean_streaming.desktop_sharpen_pct = pct;
        self.debounced_mask |= FIELD_DESKTOP_SHARPEN;
        self.validation_error = None;
        Ok(wire)
    }

    pub fn set_desktop_mipmap_bias(&mut self, raw_bias: f64) -> Result<f64, String> {
        let clamped = clamp_desktop_mipmap_bias(raw_bias).map_err(|e| e.to_string())?;
        self.draft_streaming.desktop_mipmap_bias = clamped;
        self.clean_streaming.desktop_mipmap_bias = clamped;
        self.debounced_mask |= FIELD_DESKTOP_MIPMAP;
        self.validation_error = None;
        Ok(clamped)
    }

    pub fn set_active_game_bitrate_mbps(&mut self, raw_mbps: u16) -> u16 {
        let clamped = self.draft_streaming.set_active_game_bitrate_mbps(raw_mbps);
        self.clean_streaming.game_bitrate = self.draft_streaming.game_bitrate;
        self.debounced_mask |= FIELD_GAME_BITRATE;
        self.validation_error = None;
        clamped
    }

    pub fn set_game_sharpen_pct(&mut self, pct: u8) -> Result<f64, String> {
        let wire = sharpen_ui_pct_to_wire(pct).map_err(|e| e.to_string())?;
        self.draft_streaming.game_sharpen_pct = pct;
        self.clean_streaming.game_sharpen_pct = pct;
        self.debounced_mask |= FIELD_GAME_SHARPEN;
        self.validation_error = None;
        Ok(wire)
    }

    pub fn set_game_gamma_ui(&mut self, ui_gamma: f64, dp_vr: bool) -> Result<f64, String> {
        let wire = gamma_ui_to_wire(ui_gamma, dp_vr).map_err(|e| e.to_string())?;
        let normalized_ui = gamma_wire_to_ui(wire, dp_vr).map_err(|e| e.to_string())?;
        self.draft_streaming.game_gamma_ui = normalized_ui;
        self.clean_streaming.game_gamma_ui = normalized_ui;
        self.debounced_mask |= FIELD_GAME_GAMMA_UI;
        self.validation_error = None;
        Ok(wire)
    }

    pub fn set_controller_sensitivity_pct(&mut self, pct: u8) -> Result<u8, String> {
        let wire = controller_sensitivity_ui_to_wire(pct).map_err(|e| e.to_string())?;
        self.draft_streaming.game_controller_sensitivity_pct = pct;
        self.clean_streaming.game_controller_sensitivity_pct = pct;
        self.debounced_mask |= FIELD_GAME_SENSITIVITY;
        self.validation_error = None;
        Ok(wire)
    }

    pub fn set_audio_mic_volume_pct(&mut self, raw_pct: u8) -> u8 {
        let clamped = self.draft_streaming.set_audio_mic_volume_pct(raw_pct);
        self.clean_streaming.audio_mic_volume_pct = clamped;
        self.debounced_mask |= FIELD_AUDIO_MIC_VOLUME;
        self.validation_error = None;
        clamped
    }

    pub fn is_game_display_default(&self) -> bool {
        self.draft_streaming.is_game_display_default()
    }

    pub fn is_audio_default(&self) -> bool {
        self.draft_streaming.is_audio_default()
    }

    pub fn reset_game_display_defaults(&mut self) -> Result<Option<ControlCommand>, String> {
        self.apply_streaming_immediate(|s| s.reset_game_display_defaults())
    }

    pub fn reset_audio_defaults(&mut self) -> Result<Option<ControlCommand>, String> {
        self.apply_streaming_immediate(|s| s.reset_audio_defaults())
    }
}
