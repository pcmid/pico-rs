use std::collections::{BTreeMap, HashMap, HashSet};

use openxr_sys::{Action, ActionSet, ActionType, Handle, Path, Time, Vector2f as XrVector2f};
use pico_ipc::shm::{ControllerInputState, PoseFrameData, Vec3f};
use pico_ipc::time::MonotonicNs;

use crate::tracking::{ResolvedSpaceState, apply_local_offset, resolve_motion_pose};

use super::types::{
    ANALOG_CLICK_THRESHOLD, AnalogAxisKind, BindingSource, CONTROLLER_AIM_OFFSET_LOCAL, HandSide,
    InteractionProfileKind, PathTable, PoseTarget, TopLevelUser,
};

#[derive(Clone, Debug)]
pub struct ActionSetState {
    pub handle: ActionSet,
    pub name: String,
    pub localized_name: String,
    pub priority: u32,
    pub actions: Vec<Action>,
}

#[derive(Clone, Debug)]
pub struct ActionStateDef {
    pub handle: Action,
    pub action_set: ActionSet,
    pub name: String,
    pub localized_name: String,
    pub action_type: ActionType,
    pub subaction_paths: Vec<Path>,
}

#[derive(Clone, Debug)]
pub struct SuggestedBindingEntry {
    pub action: Action,
    pub binding_path: Path,
    pub binding_path_str: String,
    pub top_level_user: TopLevelUser,
    pub source: BindingSource,
}

#[derive(Clone, Copy, Debug)]
pub struct SyncedBoolState {
    pub current: bool,
    pub changed_since_last_sync: bool,
    pub last_change_time: Time,
    pub is_active: bool,
}

impl Default for SyncedBoolState {
    fn default() -> Self {
        Self {
            current: false,
            changed_since_last_sync: false,
            last_change_time: Time::from_nanos(0),
            is_active: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SyncedFloatState {
    pub current: f32,
    pub changed_since_last_sync: bool,
    pub last_change_time: Time,
    pub is_active: bool,
}

impl Default for SyncedFloatState {
    fn default() -> Self {
        Self {
            current: 0.0,
            changed_since_last_sync: false,
            last_change_time: Time::from_nanos(0),
            is_active: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SyncedVec2State {
    pub current: XrVector2f,
    pub changed_since_last_sync: bool,
    pub last_change_time: Time,
    pub is_active: bool,
}

impl Default for SyncedVec2State {
    fn default() -> Self {
        Self {
            current: XrVector2f { x: 0.0, y: 0.0 },
            changed_since_last_sync: false,
            last_change_time: Time::from_nanos(0),
            is_active: false,
        }
    }
}

/// 会话级已附加 ActionSet 的同步状态与活跃 Profile。
#[derive(Clone, Debug, Default)]
pub struct SessionInputState {
    pub attached_action_sets: Vec<ActionSet>,
    pub active_profiles: BTreeMap<TopLevelUser, InteractionProfileKind>,
    pub bool_states: HashMap<(u64, u64), SyncedBoolState>,
    pub float_states: HashMap<(u64, u64), SyncedFloatState>,
    pub vec2_states: HashMap<(u64, u64), SyncedVec2State>,
    pub pose_active: HashMap<(u64, u64), bool>,
}

impl SessionInputState {
    pub fn is_attached(&self) -> bool {
        !self.attached_action_sets.is_empty()
    }

    pub fn is_action_set_attached(&self, set: ActionSet) -> bool {
        self.attached_action_sets.contains(&set)
    }

    /// 根据已建议的 Profile 绑定，为每个顶层用户路径按优先级选定当前活跃 Interaction Profile。
    pub fn select_active_profiles(
        &mut self,
        suggested: &BTreeMap<InteractionProfileKind, Vec<SuggestedBindingEntry>>,
        actions: &HashMap<u64, ActionStateDef>,
    ) {
        self.active_profiles.clear();
        let attached_set: HashSet<u64> = self
            .attached_action_sets
            .iter()
            .map(|s| s.into_raw())
            .collect();

        for user in [
            TopLevelUser::LeftHand,
            TopLevelUser::RightHand,
            TopLevelUser::EyesExt,
        ] {
            let mut best: Option<(u8, InteractionProfileKind)> = None;
            for (&profile, bindings) in suggested {
                let has_relevant = bindings.iter().any(|b| {
                    b.top_level_user == user
                        && actions
                            .get(&b.action.into_raw())
                            .is_some_and(|def| attached_set.contains(&def.action_set.into_raw()))
                });
                if !has_relevant {
                    continue;
                }
                match user {
                    TopLevelUser::EyesExt => {
                        if profile == InteractionProfileKind::ExtEyeGaze {
                            best = Some((0, profile));
                        }
                    }
                    TopLevelUser::LeftHand | TopLevelUser::RightHand => {
                        if let Some(prio) = profile.hand_priority()
                            && best.is_none_or(|(best_prio, _)| prio < best_prio)
                        {
                            best = Some((prio, profile));
                        }
                    }
                }
            }
            if let Some((_, profile)) = best {
                self.active_profiles.insert(user, profile);
            }
        }
    }

    /// 查找某个 Action 在当前活跃 Profile 下匹配目标 `subaction_path` 的全部绑定。
    pub fn active_bindings_for_action<'a>(
        &self,
        action: Action,
        subaction_path: Path,
        paths: &PathTable,
        suggested: &'a BTreeMap<InteractionProfileKind, Vec<SuggestedBindingEntry>>,
    ) -> Vec<&'a SuggestedBindingEntry> {
        let filter_user = if subaction_path == Path::NULL {
            None
        } else {
            paths
                .lookup_str(subaction_path)
                .and_then(TopLevelUser::from_path_str)
        };

        let mut out = Vec::new();
        for (&user, &profile) in &self.active_profiles {
            if let Some(req_user) = filter_user
                && req_user != user
            {
                continue;
            }
            if let Some(entries) = suggested.get(&profile) {
                for entry in entries {
                    if entry.action == action && entry.top_level_user == user {
                        out.push(entry);
                    }
                }
            }
        }
        out
    }

    /// 针对 `xrSyncActions` 指定活跃 ActionSet（含可选 subaction 过滤），将最新 `PICOTRK2` 帧状态同步到各个 Action。
    pub fn sync_from_frame(
        &mut self,
        active_set_filters: &HashMap<u64, HashSet<u64>>,
        frame: Option<&PoseFrameData>,
        sync_time: MonotonicNs,
        paths: &PathTable,
        actions: &HashMap<u64, ActionStateDef>,
        suggested: &BTreeMap<InteractionProfileKind, Vec<SuggestedBindingEntry>>,
    ) {
        let xr_now = Time::from_nanos(sync_time.as_ns());

        for def in actions.values() {
            if !self.is_action_set_attached(def.action_set) {
                continue;
            }
            let active_subs_opt = active_set_filters.get(&def.action_set.into_raw());

            // 为 Path::NULL（聚合视图）以及每个声明的 subaction_path 分别计算同步状态。
            let mut query_paths = Vec::with_capacity(def.subaction_paths.len() + 1);
            query_paths.push(Path::NULL);
            query_paths.extend_from_slice(&def.subaction_paths);

            for sub_path in query_paths {
                let key = (def.handle.into_raw(), sub_path.into_raw());
                let bindings = match active_subs_opt {
                    None => Vec::new(),
                    Some(active_subs) => {
                        let all_active = active_subs.contains(&Path::NULL.into_raw());
                        if all_active {
                            self.active_bindings_for_action(def.handle, sub_path, paths, suggested)
                        } else if sub_path == Path::NULL {
                            self.active_bindings_for_action(
                                def.handle,
                                Path::NULL,
                                paths,
                                suggested,
                            )
                            .into_iter()
                            .filter(|b| {
                                paths
                                    .lookup_path(b.top_level_user.path_str())
                                    .is_some_and(|p| active_subs.contains(&p.into_raw()))
                            })
                            .collect()
                        } else if active_subs.contains(&sub_path.into_raw()) {
                            self.active_bindings_for_action(def.handle, sub_path, paths, suggested)
                        } else {
                            Vec::new()
                        }
                    }
                };

                match def.action_type {
                    ActionType::BOOLEAN_INPUT => {
                        let (is_active, val) = eval_bool_bindings(&bindings, frame);
                        let entry = self.bool_states.entry(key).or_default();
                        let changed = entry.current != val;
                        entry.current = val;
                        entry.changed_since_last_sync = changed;
                        if changed {
                            entry.last_change_time = xr_now;
                        }
                        entry.is_active = is_active;
                    }
                    ActionType::FLOAT_INPUT => {
                        let (is_active, val) = eval_float_bindings(&bindings, frame);
                        let entry = self.float_states.entry(key).or_default();
                        let changed = (entry.current - val).abs() > 1e-6;
                        entry.current = val;
                        entry.changed_since_last_sync = changed;
                        if changed {
                            entry.last_change_time = xr_now;
                        }
                        entry.is_active = is_active;
                    }
                    ActionType::VECTOR2F_INPUT => {
                        let (is_active, val) = eval_vec2_bindings(&bindings, frame);
                        let entry = self.vec2_states.entry(key).or_default();
                        let changed = (entry.current.x - val.x).abs() > 1e-6
                            || (entry.current.y - val.y).abs() > 1e-6;
                        entry.current = val;
                        entry.changed_since_last_sync = changed;
                        if changed {
                            entry.last_change_time = xr_now;
                        }
                        entry.is_active = is_active;
                    }
                    ActionType::POSE_INPUT => {
                        let is_active = eval_pose_active(&bindings, frame);
                        self.pose_active.insert(key, is_active);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn controller_for_side(frame: &PoseFrameData, side: HandSide) -> &ControllerInputState {
    match side {
        HandSide::Left => &frame.left_controller,
        HandSide::Right => &frame.right_controller,
    }
}

fn read_analog_axis(ctrl: &ControllerInputState, axis: AnalogAxisKind) -> f32 {
    match axis {
        AnalogAxisKind::Trigger => ctrl.trigger_value.clamp(0.0, 1.0),
        AnalogAxisKind::Grip => ctrl.grip_value.clamp(0.0, 1.0),
        AnalogAxisKind::ThumbstickX => ctrl.thumbstick.x.clamp(-1.0, 1.0),
        AnalogAxisKind::ThumbstickY => ctrl.thumbstick.y.clamp(-1.0, 1.0),
    }
}

fn eval_bool_bindings(
    bindings: &[&SuggestedBindingEntry],
    frame: Option<&PoseFrameData>,
) -> (bool, bool) {
    let Some(frame) = frame else {
        return (false, false);
    };
    let mut any_active = false;
    let mut combined = false;
    for b in bindings {
        match b.source {
            BindingSource::Boolean {
                side,
                bit_mask,
                touched,
                fallback_analog,
            } => {
                let ctrl = controller_for_side(frame, side);
                if ctrl.active == 0 {
                    continue;
                }
                any_active = true;
                let word = if touched {
                    ctrl.buttons_touched | ctrl.buttons_pressed
                } else {
                    ctrl.buttons_pressed
                };
                let mut pressed = (word & bit_mask) != 0;
                if !pressed
                    && !touched
                    && let Some(axis) = fallback_analog
                {
                    pressed = read_analog_axis(ctrl, axis) >= ANALOG_CLICK_THRESHOLD;
                }
                combined |= pressed;
            }
            BindingSource::Float {
                side,
                axis,
                fallback_button_mask,
            } => {
                let ctrl = controller_for_side(frame, side);
                if ctrl.active == 0 {
                    continue;
                }
                any_active = true;
                let pressed = read_analog_axis(ctrl, axis) >= ANALOG_CLICK_THRESHOLD
                    || (ctrl.buttons_pressed & fallback_button_mask) != 0;
                combined |= pressed;
            }
            _ => {}
        }
    }
    (any_active, combined)
}

fn eval_float_bindings(
    bindings: &[&SuggestedBindingEntry],
    frame: Option<&PoseFrameData>,
) -> (bool, f32) {
    let Some(frame) = frame else {
        return (false, 0.0);
    };
    let mut any_active = false;
    let mut best_val = 0.0f32;
    for b in bindings {
        match b.source {
            BindingSource::Float {
                side,
                axis,
                fallback_button_mask,
            } => {
                let ctrl = controller_for_side(frame, side);
                if ctrl.active == 0 {
                    continue;
                }
                any_active = true;
                let mut val = read_analog_axis(ctrl, axis);
                if val == 0.0
                    && fallback_button_mask != 0
                    && (ctrl.buttons_pressed & fallback_button_mask) != 0
                {
                    val = 1.0;
                }
                if val.abs() > best_val.abs() {
                    best_val = val;
                }
            }
            BindingSource::Boolean {
                side,
                bit_mask,
                touched,
                fallback_analog,
            } => {
                let ctrl = controller_for_side(frame, side);
                if ctrl.active == 0 {
                    continue;
                }
                any_active = true;
                let word = if touched {
                    ctrl.buttons_touched | ctrl.buttons_pressed
                } else {
                    ctrl.buttons_pressed
                };
                let val = if (word & bit_mask) != 0 {
                    1.0
                } else if !touched && let Some(axis) = fallback_analog {
                    read_analog_axis(ctrl, axis)
                } else {
                    0.0
                };
                if val.abs() > best_val.abs() {
                    best_val = val;
                }
            }
            _ => {}
        }
    }
    (any_active, best_val)
}

fn eval_vec2_bindings(
    bindings: &[&SuggestedBindingEntry],
    frame: Option<&PoseFrameData>,
) -> (bool, XrVector2f) {
    let Some(frame) = frame else {
        return (false, XrVector2f { x: 0.0, y: 0.0 });
    };
    let mut any_active = false;
    let mut best = XrVector2f { x: 0.0, y: 0.0 };
    let mut best_mag_sq = -1.0f32;
    for b in bindings {
        if let BindingSource::Vector2 { side } = b.source {
            let ctrl = controller_for_side(frame, side);
            if ctrl.active == 0 {
                continue;
            }
            any_active = true;
            let x = ctrl.thumbstick.x.clamp(-1.0, 1.0);
            let y = ctrl.thumbstick.y.clamp(-1.0, 1.0);
            let mag_sq = x * x + y * y;
            if mag_sq > best_mag_sq {
                best_mag_sq = mag_sq;
                best = XrVector2f { x, y };
            }
        }
    }
    (any_active, best)
}

fn eval_pose_active(bindings: &[&SuggestedBindingEntry], frame: Option<&PoseFrameData>) -> bool {
    let Some(frame) = frame else {
        return false;
    };
    bindings.iter().any(|b| match b.source {
        BindingSource::Pose(PoseTarget::ControllerGrip(side) | PoseTarget::ControllerAim(side)) => {
            controller_for_side(frame, side).active != 0
        }
        BindingSource::Pose(PoseTarget::EyeGaze) => frame.eye_gaze.active != 0,
        _ => false,
    })
}

/// 解析 Action Pose 空间在追踪世界系下的位姿（原生透传，不做未来外推；以及眼动采样时间，如适用）。
pub fn resolve_pose_target_in_world(
    target: PoseTarget,
    frame: &PoseFrameData,
    _target_time: MonotonicNs,
) -> (ResolvedSpaceState, Option<MonotonicNs>) {
    match target {
        PoseTarget::ControllerGrip(side) => {
            let ctrl = controller_for_side(frame, side);
            if ctrl.active == 0 {
                return (ResolvedSpaceState::untracked(), None);
            }
            (resolve_motion_pose(&ctrl.motion), None)
        }
        PoseTarget::ControllerAim(side) => {
            let ctrl = controller_for_side(frame, side);
            if ctrl.active == 0 {
                return (ResolvedSpaceState::untracked(), None);
            }
            let grip = resolve_motion_pose(&ctrl.motion);
            (apply_local_offset(grip, CONTROLLER_AIM_OFFSET_LOCAL), None)
        }
        PoseTarget::EyeGaze => {
            if frame.eye_gaze.active == 0 {
                return (ResolvedSpaceState::untracked(), None);
            }
            let motion = pico_ipc::shm::MotionPoseState {
                pose: frame.eye_gaze.pose,
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: crate::tracking::POSE_FLAGS_TRACKED,
            };
            (resolve_motion_pose(&motion), Some(frame.sample_time))
        }
    }
}
