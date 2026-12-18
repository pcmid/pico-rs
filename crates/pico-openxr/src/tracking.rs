//! `PICOTRK2` 追踪位姿解析（原生透传，不做未来外推）、立体视图合成与 `timespec` 双向无损转换。

use openxr_sys::{
    Fovf, Posef as XrPosef, Quaternionf as XrQuaternionf, Result as XrResult, SpaceLocationFlags,
    SpaceVelocityFlags, Time, Vector3f as XrVector3f, View, ViewStateFlags,
};
use pico_ipc::shm::{
    EyeFovRad, MotionPoseState, OPTICAL_FLAG_FOV_VALID, OPTICAL_FLAG_IPD_VALID,
    OPTICAL_FLAG_VIEW_LOCATIONS_VALID, OpticalConfigData, Posef, Quatf, Vec3f,
};

/// `MotionPoseState.flags` 与 `HandJointSample.flags` 位域定义（低 4 位与 `XrSpaceLocationFlags` 对齐）。
pub const POSE_FLAG_ORIENTATION_VALID: u32 = 1 << 0;
pub const POSE_FLAG_POSITION_VALID: u32 = 1 << 1;
pub const POSE_FLAG_ORIENTATION_TRACKED: u32 = 1 << 2;
pub const POSE_FLAG_POSITION_TRACKED: u32 = 1 << 3;
pub const POSE_FLAG_LINEAR_VELOCITY_VALID: u32 = 1 << 4;
pub const POSE_FLAG_ANGULAR_VELOCITY_VALID: u32 = 1 << 5;

/// 全部位姿有效且处于追踪状态的组合标志（含线速度/角速度有效）。
pub const POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY: u32 = POSE_FLAG_ORIENTATION_VALID
    | POSE_FLAG_POSITION_VALID
    | POSE_FLAG_ORIENTATION_TRACKED
    | POSE_FLAG_POSITION_TRACKED
    | POSE_FLAG_LINEAR_VELOCITY_VALID
    | POSE_FLAG_ANGULAR_VELOCITY_VALID;

/// 仅位姿有效且处于追踪状态的组合标志。
pub const POSE_FLAGS_TRACKED: u32 = POSE_FLAG_ORIENTATION_VALID
    | POSE_FLAG_POSITION_VALID
    | POSE_FLAG_ORIENTATION_TRACKED
    | POSE_FLAG_POSITION_TRACKED;

/// 默认瞳距（IPD，米）：63 mm。
pub const DEFAULT_IPD_METERS: f32 = 0.063;

/// 默认单眼推荐分辨率与上限（PICO 4 / PICO 4 Ultra 全 8 档清晰度最高 `LegendPlus = 5184×5184`）。
pub const DEFAULT_EYE_WIDTH: u32 = 2160;
pub const DEFAULT_EYE_HEIGHT: u32 = 2160;
pub const MAX_EYE_WIDTH: u32 = 5184;
pub const MAX_EYE_HEIGHT: u32 = 5184;

/// 默认 90 Hz 帧周期（纳秒）。
pub const DEFAULT_DISPLAY_PERIOD_NS: i64 = 11_111_111;

/// 左右眼默认非对称 FOV（弧度，对齐 PICO 官方 OpenXR 运行时默认初值，满足 `angle_left < angle_right`、`angle_down < angle_up`）。
pub const LEFT_EYE_FOV: Fovf = Fovf {
    angle_left: -0.916_273_24,
    angle_right: 0.741_740_4,
    angle_up: 0.752_371_55,
    angle_down: -0.752_371_55,
};

pub const RIGHT_EYE_FOV: Fovf = Fovf {
    angle_left: -0.741_740_4,
    angle_right: 0.916_273_24,
    angle_up: 0.752_371_55,
    angle_down: -0.752_371_55,
};

pub const IDENTITY_QUAT: Quatf = Quatf {
    x: 0.0,
    y: 0.0,
    z: 0.0,
    w: 1.0,
};

pub const ZERO_VEC3: Vec3f = Vec3f {
    x: 0.0,
    y: 0.0,
    z: 0.0,
};

pub const IDENTITY_POSE: Posef = Posef {
    orientation: IDENTITY_QUAT,
    position: ZERO_VEC3,
};

/// 某空间在追踪世界坐标系中的外推结果。
#[derive(Clone, Copy, Debug)]
pub struct ResolvedSpaceState {
    pub pose: Posef,
    pub location_flags: SpaceLocationFlags,
    pub linear_velocity: Vec3f,
    pub angular_velocity: Vec3f,
    pub velocity_flags: SpaceVelocityFlags,
}

impl ResolvedSpaceState {
    pub fn untracked() -> Self {
        Self {
            pose: IDENTITY_POSE,
            location_flags: SpaceLocationFlags::EMPTY,
            linear_velocity: ZERO_VEC3,
            angular_velocity: ZERO_VEC3,
            velocity_flags: SpaceVelocityFlags::EMPTY,
        }
    }

    pub fn static_pose(pose: Posef) -> Self {
        let orientation = normalize_quat(pose.orientation).unwrap_or(IDENTITY_QUAT);
        Self {
            pose: Posef {
                orientation,
                position: pose.position,
            },
            location_flags: SpaceLocationFlags::ORIENTATION_VALID
                | SpaceLocationFlags::POSITION_VALID
                | SpaceLocationFlags::ORIENTATION_TRACKED
                | SpaceLocationFlags::POSITION_TRACKED,
            linear_velocity: ZERO_VEC3,
            angular_velocity: ZERO_VEC3,
            velocity_flags: SpaceVelocityFlags::LINEAR_VALID | SpaceVelocityFlags::ANGULAR_VALID,
        }
    }
}

#[inline]
pub fn shm_pose_to_xr(pose: Posef) -> XrPosef {
    XrPosef {
        orientation: XrQuaternionf {
            x: pose.orientation.x,
            y: pose.orientation.y,
            z: pose.orientation.z,
            w: pose.orientation.w,
        },
        position: XrVector3f {
            x: pose.position.x,
            y: pose.position.y,
            z: pose.position.z,
        },
    }
}

#[inline]
pub fn xr_pose_to_shm(pose: XrPosef) -> Posef {
    Posef {
        orientation: Quatf {
            x: pose.orientation.x,
            y: pose.orientation.y,
            z: pose.orientation.z,
            w: pose.orientation.w,
        },
        position: Vec3f {
            x: pose.position.x,
            y: pose.position.y,
            z: pose.position.z,
        },
    }
}

#[inline]
pub fn shm_vec3_to_xr(v: Vec3f) -> XrVector3f {
    XrVector3f {
        x: v.x,
        y: v.y,
        z: v.z,
    }
}

#[inline]
pub fn vec3_is_finite(v: Vec3f) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}

#[inline]
pub fn vec3_is_nonzero_finite(v: Vec3f) -> bool {
    vec3_is_finite(v) && (v.x != 0.0 || v.y != 0.0 || v.z != 0.0)
}

#[inline]
pub fn quat_is_valid_xr(q: XrQuaternionf) -> bool {
    if !q.x.is_finite() || !q.y.is_finite() || !q.z.is_finite() || !q.w.is_finite() {
        return false;
    }
    let norm_sq = f64::from(q.x) * f64::from(q.x)
        + f64::from(q.y) * f64::from(q.y)
        + f64::from(q.z) * f64::from(q.z)
        + f64::from(q.w) * f64::from(q.w);
    // OpenXR 规范允许约 1% 的非单位四元数容差，拒绝零向量或严重非单位四元数。
    (0.95..=1.05).contains(&norm_sq)
}

#[inline]
pub fn xr_pose_is_valid(pose: XrPosef) -> bool {
    quat_is_valid_xr(pose.orientation)
        && pose.position.x.is_finite()
        && pose.position.y.is_finite()
        && pose.position.z.is_finite()
}

/// 归一化四元数（使用 `f64` 中间精度，保证输出单位长度；非有限或近零返回 `None`）。
pub fn normalize_quat(q: Quatf) -> Option<Quatf> {
    if !q.x.is_finite() || !q.y.is_finite() || !q.z.is_finite() || !q.w.is_finite() {
        return None;
    }
    let x = f64::from(q.x);
    let y = f64::from(q.y);
    let z = f64::from(q.z);
    let w = f64::from(q.w);
    let norm = (x * x + y * y + z * z + w * w).sqrt();
    if norm < 1e-6 || !norm.is_finite() {
        return None;
    }
    Some(Quatf {
        x: (x / norm) as f32,
        y: (y / norm) as f32,
        z: (z / norm) as f32,
        w: (w / norm) as f32,
    })
}

pub fn quat_conjugate(q: Quatf) -> Quatf {
    Quatf {
        x: -q.x,
        y: -q.y,
        z: -q.z,
        w: q.w,
    }
}

pub fn quat_mul(a: Quatf, b: Quatf) -> Quatf {
    let ax = f64::from(a.x);
    let ay = f64::from(a.y);
    let az = f64::from(a.z);
    let aw = f64::from(a.w);
    let bx = f64::from(b.x);
    let by = f64::from(b.y);
    let bz = f64::from(b.z);
    let bw = f64::from(b.w);
    Quatf {
        x: (aw * bx + ax * bw + ay * bz - az * by) as f32,
        y: (aw * by - ax * bz + ay * bw + az * bx) as f32,
        z: (aw * bz + ax * by - ay * bx + az * bw) as f32,
        w: (aw * bw - ax * bx - ay * by - az * bz) as f32,
    }
}

pub fn quat_rotate_vec3(q: Quatf, v: Vec3f) -> Vec3f {
    let qx = f64::from(q.x);
    let qy = f64::from(q.y);
    let qz = f64::from(q.z);
    let qw = f64::from(q.w);
    let vx = f64::from(v.x);
    let vy = f64::from(v.y);
    let vz = f64::from(v.z);

    // t = 2 * cross(q.xyz, v)
    let tx = 2.0 * (qy * vz - qz * vy);
    let ty = 2.0 * (qz * vx - qx * vz);
    let tz = 2.0 * (qx * vy - qy * vx);

    // v' = v + qw * t + cross(q.xyz, t)
    Vec3f {
        x: (vx + qw * tx + (qy * tz - qz * ty)) as f32,
        y: (vy + qw * ty + (qz * tx - qx * tz)) as f32,
        z: (vz + qw * tz + (qx * ty - qy * tx)) as f32,
    }
}

pub fn vec3_add(a: Vec3f, b: Vec3f) -> Vec3f {
    Vec3f {
        x: a.x + b.x,
        y: a.y + b.y,
        z: a.z + b.z,
    }
}

pub fn vec3_sub(a: Vec3f, b: Vec3f) -> Vec3f {
    Vec3f {
        x: a.x - b.x,
        y: a.y - b.y,
        z: a.z - b.z,
    }
}

pub fn vec3_scale(v: Vec3f, s: f32) -> Vec3f {
    Vec3f {
        x: v.x * s,
        y: v.y * s,
        z: v.z * s,
    }
}

pub fn vec3_cross(a: Vec3f, b: Vec3f) -> Vec3f {
    Vec3f {
        x: a.y * b.z - a.z * b.y,
        y: a.z * b.x - a.x * b.z,
        z: a.x * b.y - a.y * b.x,
    }
}

/// 刚体变换合成 `a * b`。
pub fn pose_mul(a: Posef, b: Posef) -> Posef {
    let ori = normalize_quat(quat_mul(a.orientation, b.orientation)).unwrap_or(IDENTITY_QUAT);
    let pos = vec3_add(a.position, quat_rotate_vec3(a.orientation, b.position));
    Posef {
        orientation: ori,
        position: pos,
    }
}

/// 刚体变换求逆 `inv(p)`。
pub fn pose_inverse(p: Posef) -> Posef {
    let inv_ori = quat_conjugate(normalize_quat(p.orientation).unwrap_or(IDENTITY_QUAT));
    let neg_pos = Vec3f {
        x: -p.position.x,
        y: -p.position.y,
        z: -p.position.z,
    };
    Posef {
        orientation: inv_ori,
        position: quat_rotate_vec3(inv_ori, neg_pos),
    }
}

/// 将 `target` 刚体位姿转换到 `base` 坐标系中：`inv(base) * target`。
pub fn pose_relative(target: Posef, base: Posef) -> Posef {
    pose_mul(pose_inverse(base), target)
}

/// 直接解析 `PICOTRK2` 的 [`MotionPoseState`] 位姿与原生速度（不做 PC 侧未来外推）。
///
/// 对齐官方 `picostreaming-openxr.dll`：头显侧已运行高频 IMU 预测与 ATW，PC 侧原样透传最新采样位姿及头显自带速度，
/// 仅执行四元数归一化、有限性校验与 OpenXR 标志位映射。
pub fn resolve_motion_pose(motion: &MotionPoseState) -> ResolvedSpaceState {
    let flags = motion.flags;

    let raw_ori_valid = (flags & POSE_FLAG_ORIENTATION_VALID) != 0;
    let raw_pos_valid =
        (flags & POSE_FLAG_POSITION_VALID) != 0 && vec3_is_finite(motion.pose.position);

    let normalized_ori = if raw_ori_valid {
        normalize_quat(motion.pose.orientation)
    } else {
        None
    };

    let ori_valid = normalized_ori.is_some();
    let pos_valid = raw_pos_valid;
    let ori_tracked = ori_valid && (flags & POSE_FLAG_ORIENTATION_TRACKED) != 0;
    let pos_tracked = pos_valid && (flags & POSE_FLAG_POSITION_TRACKED) != 0;

    let lin_vel_valid =
        (flags & POSE_FLAG_LINEAR_VELOCITY_VALID) != 0 && vec3_is_finite(motion.linear_velocity);
    let ang_vel_valid =
        (flags & POSE_FLAG_ANGULAR_VELOCITY_VALID) != 0 && vec3_is_finite(motion.angular_velocity);

    let orientation = normalized_ori.unwrap_or(IDENTITY_QUAT);
    let position = if pos_valid {
        motion.pose.position
    } else {
        ZERO_VEC3
    };

    let mut location_flags = SpaceLocationFlags::EMPTY;
    if ori_valid {
        location_flags |= SpaceLocationFlags::ORIENTATION_VALID;
    }
    if pos_valid {
        location_flags |= SpaceLocationFlags::POSITION_VALID;
    }
    if ori_tracked {
        location_flags |= SpaceLocationFlags::ORIENTATION_TRACKED;
    }
    if pos_tracked {
        location_flags |= SpaceLocationFlags::POSITION_TRACKED;
    }

    let mut velocity_flags = SpaceVelocityFlags::EMPTY;
    let linear_velocity = if lin_vel_valid {
        velocity_flags |= SpaceVelocityFlags::LINEAR_VALID;
        motion.linear_velocity
    } else {
        ZERO_VEC3
    };
    let angular_velocity = if ang_vel_valid {
        velocity_flags |= SpaceVelocityFlags::ANGULAR_VALID;
        motion.angular_velocity
    } else {
        ZERO_VEC3
    };

    ResolvedSpaceState {
        pose: Posef {
            orientation,
            position,
        },
        location_flags,
        linear_velocity,
        angular_velocity,
        velocity_flags,
    }
}

/// 将局部偏移 `local_offset` 叠加到已解析的刚体空间状态（保持线速度与角速度刚体一致）。
pub fn apply_local_offset(base: ResolvedSpaceState, local_offset: Posef) -> ResolvedSpaceState {
    let offset_world = quat_rotate_vec3(base.pose.orientation, local_offset.position);
    let pose = pose_mul(base.pose, local_offset);

    let linear_velocity = if base
        .velocity_flags
        .contains(SpaceVelocityFlags::LINEAR_VALID)
    {
        if base
            .velocity_flags
            .contains(SpaceVelocityFlags::ANGULAR_VALID)
        {
            vec3_add(
                base.linear_velocity,
                vec3_cross(base.angular_velocity, offset_world),
            )
        } else {
            base.linear_velocity
        }
    } else {
        ZERO_VEC3
    };

    ResolvedSpaceState {
        pose,
        location_flags: base.location_flags,
        linear_velocity,
        angular_velocity: base.angular_velocity,
        velocity_flags: base.velocity_flags,
    }
}

/// 计算 `target` 相对于 `base` 的相对位姿与相对速度（均在 `base` 坐标系下表达）。
pub fn compute_relative_space(
    target: ResolvedSpaceState,
    base: ResolvedSpaceState,
) -> ResolvedSpaceState {
    let location_flags = target.location_flags & base.location_flags;

    let mut pose = IDENTITY_POSE;
    let inv_base_ori = quat_conjugate(base.pose.orientation);
    if location_flags.contains(SpaceLocationFlags::ORIENTATION_VALID) {
        pose.orientation = normalize_quat(quat_mul(inv_base_ori, target.pose.orientation))
            .unwrap_or(IDENTITY_QUAT);
    }
    if location_flags.contains(SpaceLocationFlags::POSITION_VALID) {
        let delta_world = vec3_sub(target.pose.position, base.pose.position);
        pose.position = quat_rotate_vec3(inv_base_ori, delta_world);
    }

    let mut velocity_flags = SpaceVelocityFlags::EMPTY;
    let mut linear_velocity = ZERO_VEC3;
    let mut angular_velocity = ZERO_VEC3;

    if base
        .location_flags
        .contains(SpaceLocationFlags::ORIENTATION_VALID)
        && target
            .velocity_flags
            .contains(SpaceVelocityFlags::LINEAR_VALID)
        && base
            .velocity_flags
            .contains(SpaceVelocityFlags::LINEAR_VALID)
    {
        let mut rel_lin_world = vec3_sub(target.linear_velocity, base.linear_velocity);
        if base
            .velocity_flags
            .contains(SpaceVelocityFlags::ANGULAR_VALID)
            && location_flags.contains(SpaceLocationFlags::POSITION_VALID)
        {
            let r_world = vec3_sub(target.pose.position, base.pose.position);
            rel_lin_world = vec3_sub(rel_lin_world, vec3_cross(base.angular_velocity, r_world));
        }
        linear_velocity = quat_rotate_vec3(inv_base_ori, rel_lin_world);
        velocity_flags |= SpaceVelocityFlags::LINEAR_VALID;
    }

    if base
        .location_flags
        .contains(SpaceLocationFlags::ORIENTATION_VALID)
        && target
            .velocity_flags
            .contains(SpaceVelocityFlags::ANGULAR_VALID)
        && base
            .velocity_flags
            .contains(SpaceVelocityFlags::ANGULAR_VALID)
    {
        let rel_ang_world = vec3_sub(target.angular_velocity, base.angular_velocity);
        angular_velocity = quat_rotate_vec3(inv_base_ori, rel_ang_world);
        velocity_flags |= SpaceVelocityFlags::ANGULAR_VALID;
    }

    ResolvedSpaceState {
        pose,
        location_flags,
        linear_velocity,
        angular_velocity,
        velocity_flags,
    }
}

fn eye_fov_rad_to_xr(fov: EyeFovRad) -> Option<Fovf> {
    const MAX_HALF_FOV_RAD: f32 = core::f32::consts::FRAC_PI_2;
    if !fov.angle_left.is_finite()
        || !fov.angle_right.is_finite()
        || !fov.angle_up.is_finite()
        || !fov.angle_down.is_finite()
    {
        return None;
    }
    if fov.angle_left.abs() >= MAX_HALF_FOV_RAD
        || fov.angle_right.abs() >= MAX_HALF_FOV_RAD
        || fov.angle_up.abs() >= MAX_HALF_FOV_RAD
        || fov.angle_down.abs() >= MAX_HALF_FOV_RAD
    {
        return None;
    }
    if fov.angle_left >= fov.angle_right || fov.angle_down >= fov.angle_up {
        return None;
    }
    Some(Fovf {
        angle_left: fov.angle_left,
        angle_right: fov.angle_right,
        angle_up: fov.angle_up,
        angle_down: fov.angle_down,
    })
}

fn validate_eye_offset_pose(pose: Posef) -> Option<Posef> {
    let orientation = normalize_quat(pose.orientation)?;
    if !vec3_is_finite(pose.position) {
        return None;
    }
    Some(Posef {
        orientation,
        position: pose.position,
    })
}

/// 解析当前双目相对头显追踪中心的局部偏移 `(left_offset, right_offset)`：
/// 优先使用 `ViewLocationsEvent` 动态标定值，缺失时按 `IpdChangedEvent` 或默认瞳距生成对称偏移。
pub fn resolve_stereo_eye_offsets(optics: Option<&OpticalConfigData>) -> (Posef, Posef) {
    if let Some(opt) = optics {
        if (opt.flags & OPTICAL_FLAG_VIEW_LOCATIONS_VALID) != 0
            && let (Some(l), Some(r)) = (
                validate_eye_offset_pose(opt.left_view_pose),
                validate_eye_offset_pose(opt.right_view_pose),
            )
        {
            return (l, r);
        }
        symmetric_ipd_offsets(resolve_ipd_meters(Some(opt)))
    } else {
        symmetric_ipd_offsets(DEFAULT_IPD_METERS)
    }
}

/// 从 `xrEndFrame` 提交的投影层双目位姿（位于 `proj.space` 应用参考空间）反解出渲染该帧时对应的
/// `PICOTRK2` 头显追踪世界系头部位姿：先消去单眼局部偏移 `(left_offset, right_offset)`，再左乘 `proj_space_in_world`。
pub fn reconstruct_world_head_pose_from_views(
    proj_space_in_world: Option<Posef>,
    view_poses_in_proj: &[Posef],
    left_offset: Posef,
    right_offset: Posef,
) -> Posef {
    let Some(&first_view) = view_poses_in_proj.first() else {
        return proj_space_in_world.unwrap_or(IDENTITY_POSE);
    };
    let head_l = pose_mul(first_view, pose_inverse(left_offset));
    let head_in_proj = if let Some(&second_view) = view_poses_in_proj.get(1) {
        let head_r = pose_mul(second_view, pose_inverse(right_offset));
        midpoint_rigid_pose(head_l, head_r)
    } else {
        head_l
    };
    match proj_space_in_world {
        Some(space_world) => pose_mul(space_world, head_in_proj),
        None => head_in_proj,
    }
}

fn midpoint_rigid_pose(a: Posef, b: Posef) -> Posef {
    let dot = f64::from(a.orientation.x) * f64::from(b.orientation.x)
        + f64::from(a.orientation.y) * f64::from(b.orientation.y)
        + f64::from(a.orientation.z) * f64::from(b.orientation.z)
        + f64::from(a.orientation.w) * f64::from(b.orientation.w);
    let sign = if dot < 0.0 { -1.0_f32 } else { 1.0_f32 };
    let orientation = normalize_quat(Quatf {
        x: a.orientation.x + sign * b.orientation.x,
        y: a.orientation.y + sign * b.orientation.y,
        z: a.orientation.z + sign * b.orientation.z,
        w: a.orientation.w + sign * b.orientation.w,
    })
    .unwrap_or(a.orientation);
    let position = Vec3f {
        x: 0.5 * (a.position.x + b.position.x),
        y: 0.5 * (a.position.y + b.position.y),
        z: 0.5 * (a.position.z + b.position.z),
    };
    Posef {
        orientation,
        position,
    }
}

/// 根据 HMD 相对目标参考空间的位姿及可选 `PICOTRK2` 动态光学参数合成双目立体视图（左眼 0，右眼 1）。
///
/// - 优先使用 `ViewLocationsEvent` 提供的逐眼相对位姿；缺失时退回 `IpdChangedEvent` 实测瞳距；均缺失时退回 `DEFAULT_IPD_METERS`；
/// - 优先使用 `FovChangedEvent` 提供的原生 OpenXR 动态弧度视场角；缺失或越界时退回默认 `LEFT_EYE_FOV` / `RIGHT_EYE_FOV`。
pub fn build_stereo_views_with_optics(
    hmd_in_base: ResolvedSpaceState,
    optics: Option<&OpticalConfigData>,
) -> (ViewStateFlags, [View; 2]) {
    let (left_offset, right_offset) = resolve_stereo_eye_offsets(optics);

    let (left_fov, right_fov) = if let Some(opt) = optics
        && (opt.flags & OPTICAL_FLAG_FOV_VALID) != 0
    {
        match (
            eye_fov_rad_to_xr(opt.left_fov),
            eye_fov_rad_to_xr(opt.right_fov),
        ) {
            (Some(l), Some(r)) => (l, r),
            _ => (LEFT_EYE_FOV, RIGHT_EYE_FOV),
        }
    } else {
        (LEFT_EYE_FOV, RIGHT_EYE_FOV)
    };

    build_stereo_views_raw(hmd_in_base, left_offset, right_offset, left_fov, right_fov)
}

fn resolve_ipd_meters(optics: Option<&OpticalConfigData>) -> f32 {
    if let Some(opt) = optics
        && (opt.flags & OPTICAL_FLAG_IPD_VALID) != 0
        && opt.ipd_meters.is_finite()
        && (0.04..=0.09).contains(&opt.ipd_meters)
    {
        opt.ipd_meters
    } else {
        DEFAULT_IPD_METERS
    }
}

fn symmetric_ipd_offsets(ipd_meters: f32) -> (Posef, Posef) {
    let half_ipd = 0.5 * ipd_meters;
    (
        Posef {
            orientation: IDENTITY_QUAT,
            position: Vec3f {
                x: -half_ipd,
                y: 0.0,
                z: 0.0,
            },
        },
        Posef {
            orientation: IDENTITY_QUAT,
            position: Vec3f {
                x: half_ipd,
                y: 0.0,
                z: 0.0,
            },
        },
    )
}

fn build_stereo_views_raw(
    hmd_in_base: ResolvedSpaceState,
    left_offset: Posef,
    right_offset: Posef,
    left_fov: Fovf,
    right_fov: Fovf,
) -> (ViewStateFlags, [View; 2]) {
    let left_pose = pose_mul(hmd_in_base.pose, left_offset);
    let right_pose = pose_mul(hmd_in_base.pose, right_offset);

    let mut view_state_flags = ViewStateFlags::EMPTY;
    if hmd_in_base
        .location_flags
        .contains(SpaceLocationFlags::ORIENTATION_VALID)
    {
        view_state_flags |= ViewStateFlags::ORIENTATION_VALID;
    }
    if hmd_in_base
        .location_flags
        .contains(SpaceLocationFlags::POSITION_VALID)
    {
        view_state_flags |= ViewStateFlags::POSITION_VALID;
    }
    if hmd_in_base
        .location_flags
        .contains(SpaceLocationFlags::ORIENTATION_TRACKED)
    {
        view_state_flags |= ViewStateFlags::ORIENTATION_TRACKED;
    }
    if hmd_in_base
        .location_flags
        .contains(SpaceLocationFlags::POSITION_TRACKED)
    {
        view_state_flags |= ViewStateFlags::POSITION_TRACKED;
    }

    let views = [
        View {
            ty: View::TYPE,
            next: std::ptr::null_mut(),
            pose: shm_pose_to_xr(left_pose),
            fov: left_fov,
        },
        View {
            ty: View::TYPE,
            next: std::ptr::null_mut(),
            pose: shm_pose_to_xr(right_pose),
            fov: right_fov,
        },
    ];

    (view_state_flags, views)
}

/// 将 `XrTime`（同源 `CLOCK_MONOTONIC` 纳秒）无损转换为 POSIX `libc::timespec`。
pub fn xr_time_to_timespec(time: Time) -> Result<libc::timespec, XrResult> {
    let ns = time.as_nanos();
    if ns <= 0 {
        return Err(XrResult::ERROR_TIME_INVALID);
    }
    let tv_sec = ns / 1_000_000_000;
    let tv_nsec = ns % 1_000_000_000;
    Ok(libc::timespec {
        tv_sec: tv_sec as libc::time_t,
        tv_nsec: tv_nsec as libc::c_long,
    })
}

/// 将 POSIX `CLOCK_MONOTONIC` `libc::timespec` 无损转换为 `XrTime`（同源 `MonotonicNs`）。
pub fn timespec_to_xr_time(ts: &libc::timespec) -> Result<Time, XrResult> {
    if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
        return Err(XrResult::ERROR_TIME_INVALID);
    }
    let total = i128::from(ts.tv_sec)
        .checked_mul(1_000_000_000)
        .and_then(|v| v.checked_add(i128::from(ts.tv_nsec)))
        .ok_or(XrResult::ERROR_TIME_INVALID)?;
    if total <= 0 || total > i128::from(i64::MAX) {
        return Err(XrResult::ERROR_TIME_INVALID);
    }
    Ok(Time::from_nanos(total as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaw_quat(rad: f32) -> Quatf {
        let half = 0.5 * rad;
        Quatf {
            x: 0.0,
            y: half.sin(),
            z: 0.0,
            w: half.cos(),
        }
    }

    #[test]
    fn resolve_motion_pose_passes_through_pose_and_native_velocity_without_extrapolation() {
        let motion = MotionPoseState {
            pose: Posef {
                orientation: yaw_quat(0.3),
                position: Vec3f {
                    x: 1.0,
                    y: 1.5,
                    z: -0.4,
                },
            },
            linear_velocity: Vec3f {
                x: 3.0,
                y: -1.0,
                z: 2.0,
            },
            angular_velocity: Vec3f {
                x: 0.2,
                y: 1.5,
                z: -0.5,
            },
            flags: POSE_FLAGS_FULL_TRACKED_WITH_VELOCITY,
        };
        let resolved = resolve_motion_pose(&motion);
        assert_eq!(resolved.pose.position, motion.pose.position);
        assert!((resolved.pose.orientation.y - motion.pose.orientation.y).abs() < 1e-6);
        assert!((resolved.pose.orientation.w - motion.pose.orientation.w).abs() < 1e-6);
        assert_eq!(resolved.linear_velocity, motion.linear_velocity);
        assert_eq!(resolved.angular_velocity, motion.angular_velocity);
        assert_eq!(
            resolved.velocity_flags,
            SpaceVelocityFlags::LINEAR_VALID | SpaceVelocityFlags::ANGULAR_VALID
        );
    }

    #[test]
    fn dynamic_optics_overrides_fov_view_locations_and_ipd_with_safe_fallback() {
        let hmd = ResolvedSpaceState::static_pose(Posef {
            orientation: IDENTITY_QUAT,
            position: Vec3f {
                x: 0.0,
                y: 1.50,
                z: 0.0,
            },
        });

        // 1) 无动态光学参数时精确退回默认 IPD 与默认 FOV
        let (_, default_views) = build_stereo_views_with_optics(hmd, None);
        assert!(
            (default_views[1].pose.position.x
                - default_views[0].pose.position.x
                - DEFAULT_IPD_METERS)
                .abs()
                < 1e-6
        );
        assert_eq!(default_views[0].fov.angle_left, LEFT_EYE_FOV.angle_left);

        // 2) 仅 IPD 与 FOV 有效时原样应用动态 IPD 与原生弧度 FOV（严禁二次 atan 压缩视锥）
        let opt_ipd_fov = OpticalConfigData {
            left_fov: EyeFovRad {
                angle_left: -0.916_273,
                angle_right: 0.741_741,
                angle_up: 0.752_371,
                angle_down: -0.752_371,
            },
            right_fov: EyeFovRad {
                angle_left: -0.741_741,
                angle_right: 0.916_273,
                angle_up: 0.752_371,
                angle_down: -0.752_371,
            },
            ipd_meters: 0.068,
            flags: OPTICAL_FLAG_FOV_VALID | OPTICAL_FLAG_IPD_VALID,
            ..OpticalConfigData::default()
        };
        let (_, dyn_views) = build_stereo_views_with_optics(hmd, Some(&opt_ipd_fov));
        assert!((dyn_views[0].pose.position.x - (-0.034)).abs() < 1e-6);
        assert!((dyn_views[1].pose.position.x - 0.034).abs() < 1e-6);
        assert!((dyn_views[0].fov.angle_left - (-0.916_273)).abs() < 1e-6);
        assert!((dyn_views[0].fov.angle_right - 0.741_741).abs() < 1e-6);
        assert!((dyn_views[1].fov.angle_left - (-0.741_741)).abs() < 1e-6);
        assert!((dyn_views[1].fov.angle_right - 0.916_273).abs() < 1e-6);

        // 3) ViewLocationsEvent 存在时优先采用实测逐眼偏移
        let opt_views = OpticalConfigData {
            left_view_pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: -0.031_45,
                    y: 0.002,
                    z: -0.015,
                },
            },
            right_view_pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: 0.031_45,
                    y: 0.002,
                    z: -0.015,
                },
            },
            flags: OPTICAL_FLAG_FOV_VALID | OPTICAL_FLAG_VIEW_LOCATIONS_VALID,
            ..opt_ipd_fov
        };
        let (_, viewloc_views) = build_stereo_views_with_optics(hmd, Some(&opt_views));
        assert!((viewloc_views[0].pose.position.x - (-0.031_45)).abs() < 1e-6);
        assert!((viewloc_views[0].pose.position.y - 1.502).abs() < 1e-6);
        assert!((viewloc_views[1].pose.position.z - (-0.015)).abs() < 1e-6);
    }

    #[test]
    fn reconstruct_world_head_pose_inverts_recentered_reference_space_and_eye_offsets() {
        // 模拟 xrizer ResetSeatedZeroPose 创建带 47° 偏航角 + 平移偏移的参考空间
        let space_in_world = Posef {
            orientation: yaw_quat(0.820_304_75),
            position: Vec3f {
                x: 0.35,
                y: -0.12,
                z: -0.48,
            },
        };
        let true_world_head = Posef {
            orientation: normalize_quat(Quatf {
                x: 0.14,
                y: -0.38,
                z: 0.09,
                w: 0.909_7,
            })
            .unwrap(),
            position: Vec3f {
                x: -0.18,
                y: 1.62,
                z: 0.27,
            },
        };
        let opt = OpticalConfigData {
            left_view_pose: Posef {
                orientation: yaw_quat(0.035),
                position: Vec3f {
                    x: -0.0315,
                    y: 0.001,
                    z: -0.012,
                },
            },
            right_view_pose: Posef {
                orientation: yaw_quat(-0.035),
                position: Vec3f {
                    x: 0.0315,
                    y: 0.001,
                    z: -0.012,
                },
            },
            flags: OPTICAL_FLAG_VIEW_LOCATIONS_VALID,
            ..OpticalConfigData::default()
        };

        // 1) STAGE / LOCAL 带旋转与平移偏移的空间还原
        let head_in_base = compute_relative_space(
            ResolvedSpaceState::static_pose(true_world_head),
            ResolvedSpaceState::static_pose(space_in_world),
        );
        let (_, views) = build_stereo_views_with_optics(head_in_base, Some(&opt));
        let (left_off, right_off) = resolve_stereo_eye_offsets(Some(&opt));
        let recovered = reconstruct_world_head_pose_from_views(
            Some(space_in_world),
            &[xr_pose_to_shm(views[0].pose), xr_pose_to_shm(views[1].pose)],
            left_off,
            right_off,
        );
        let dot = recovered.orientation.x * true_world_head.orientation.x
            + recovered.orientation.y * true_world_head.orientation.y
            + recovered.orientation.z * true_world_head.orientation.z
            + recovered.orientation.w * true_world_head.orientation.w;
        assert!(
            dot.abs() > 0.999_99,
            "world head orientation mismatch: recovered={:?}, expected={:?}",
            recovered.orientation,
            true_world_head.orientation
        );
        assert!((recovered.position.x - true_world_head.position.x).abs() < 1e-4);
        assert!((recovered.position.y - true_world_head.position.y).abs() < 1e-4);
        assert!((recovered.position.z - true_world_head.position.z).abs() < 1e-4);

        // 2) VIEW 空间（相机相对头显静止）还原仍精确得到头显世界位姿
        let view_space_world = pose_mul(true_world_head, IDENTITY_POSE);
        let head_in_view = compute_relative_space(
            ResolvedSpaceState::static_pose(true_world_head),
            ResolvedSpaceState::static_pose(view_space_world),
        );
        let (_, view_space_views) = build_stereo_views_with_optics(head_in_view, Some(&opt));
        let recovered_from_view = reconstruct_world_head_pose_from_views(
            Some(view_space_world),
            &[
                xr_pose_to_shm(view_space_views[0].pose),
                xr_pose_to_shm(view_space_views[1].pose),
            ],
            left_off,
            right_off,
        );
        let dot_view = recovered_from_view.orientation.x * true_world_head.orientation.x
            + recovered_from_view.orientation.y * true_world_head.orientation.y
            + recovered_from_view.orientation.z * true_world_head.orientation.z
            + recovered_from_view.orientation.w * true_world_head.orientation.w;
        assert!(dot_view.abs() > 0.999_99);
        assert!((recovered_from_view.position.x - true_world_head.position.x).abs() < 1e-4);
    }

    #[test]
    fn stereo_frustum_projection_aligns_with_headset_physical_optics() {
        // 真机实测 PICO 4 Ultra 头显线缆原始光学参数（FovChangedEvent 弧度 + ViewLocationsEvent 瞳距偏移）
        let hmd = ResolvedSpaceState::static_pose(Posef {
            orientation: IDENTITY_QUAT,
            position: Vec3f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
        });
        let half_ipd = 0.031_33_f32;
        let physical_left_fov = EyeFovRad {
            angle_left: -0.916_273,
            angle_right: 0.741_740,
            angle_up: 0.752_371,
            angle_down: -0.752_371,
        };
        let physical_right_fov = EyeFovRad {
            angle_left: -0.741_740,
            angle_right: 0.916_273,
            angle_up: 0.752_371,
            angle_down: -0.752_371,
        };
        let optics = OpticalConfigData {
            left_fov: physical_left_fov,
            right_fov: physical_right_fov,
            left_view_pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: -half_ipd,
                    y: 0.0,
                    z: 0.0,
                },
            },
            right_view_pose: Posef {
                orientation: IDENTITY_QUAT,
                position: Vec3f {
                    x: half_ipd,
                    y: 0.0,
                    z: 0.0,
                },
            },
            ipd_meters: 2.0 * half_ipd,
            flags: OPTICAL_FLAG_FOV_VALID
                | OPTICAL_FLAG_IPD_VALID
                | OPTICAL_FLAG_VIEW_LOCATIONS_VALID,
            ..OpticalConfigData::default()
        };

        let (_, views) = build_stereo_views_with_optics(hmd, Some(&optics));

        // 模拟 PC 端按 xrLocateViews 返回的 Fovf 执行标准非对称视锥透视投影得到纹理 UV，
        // 再模拟头显端合成器按物理光学视锥将该 UV 反投回双目观测角度，验证零视差角畸变。
        let project_world_to_eye_uv = |view: &View, target: [f32; 3]| -> [f32; 2] {
            let ex = target[0] - view.pose.position.x;
            let ey = target[1] - view.pose.position.y;
            let depth = -(target[2] - view.pose.position.z);
            assert!(depth > 0.0);
            let tx = ex / depth;
            let ty = ey / depth;
            let tl = view.fov.angle_left.tan();
            let tr = view.fov.angle_right.tan();
            let tu = view.fov.angle_up.tan();
            let td = view.fov.angle_down.tan();
            [(tx - tl) / (tr - tl), (tu - ty) / (tu - td)]
        };
        let unproject_headset_uv_to_angles = |phys_fov: EyeFovRad, uv: [f32; 2]| -> [f32; 2] {
            let tl = phys_fov.angle_left.tan();
            let tr = phys_fov.angle_right.tan();
            let tu = phys_fov.angle_up.tan();
            let td = phys_fov.angle_down.tan();
            let tx = tl + uv[0] * (tr - tl);
            let ty = tu - uv[1] * (tu - td);
            [tx.atan(), ty.atan()]
        };

        for target in [
            [0.0_f32, 0.0, -2.0],
            [0.8, 0.35, -2.0],
            [-0.7, -0.4, -3.5],
            [0.0, 0.0, -100.0],
        ] {
            let uv_l = project_world_to_eye_uv(&views[0], target);
            let uv_r = project_world_to_eye_uv(&views[1], target);
            let seen_l = unproject_headset_uv_to_angles(physical_left_fov, uv_l);
            let seen_r = unproject_headset_uv_to_angles(physical_right_fov, uv_r);

            let expected_ax_l = (target[0] - (-half_ipd)).atan2(-target[2]);
            let expected_ay_l = target[1].atan2(-target[2]);
            let expected_ax_r = (target[0] - half_ipd).atan2(-target[2]);
            let expected_ay_r = target[1].atan2(-target[2]);

            assert!(
                (seen_l[0] - expected_ax_l).abs() < 1e-6
                    && (seen_l[1] - expected_ay_l).abs() < 1e-6,
                "left eye angular mismatch for target {target:?}: got {seen_l:?}, expected [{expected_ax_l}, {expected_ay_l}]"
            );
            assert!(
                (seen_r[0] - expected_ax_r).abs() < 1e-6
                    && (seen_r[1] - expected_ay_r).abs() < 1e-6,
                "right eye angular mismatch for target {target:?}: got {seen_r:?}, expected [{expected_ax_r}, {expected_ay_r}]"
            );
        }

        // 正前方 2.0m 物体的双目内聚角 vergence = seen_l.x - seen_r.x 必须严格为正（正常双眼内聚，绝无外斜视墙眼发散）
        let uv_front_l = project_world_to_eye_uv(&views[0], [0.0, 0.0, -2.0]);
        let uv_front_r = project_world_to_eye_uv(&views[1], [0.0, 0.0, -2.0]);
        let vergence_rad = unproject_headset_uv_to_angles(physical_left_fov, uv_front_l)[0]
            - unproject_headset_uv_to_angles(physical_right_fov, uv_front_r)[0];
        let expected_vergence = 2.0 * (half_ipd / 2.0).atan();
        assert!((vergence_rad - expected_vergence).abs() < 1e-6);
        assert!(vergence_rad > 0.0);

        // 校验 >= pi/2 的退化视场角被安全拒绝并回退至默认官方弧度常量
        let degenerate_opt = OpticalConfigData {
            left_fov: EyeFovRad {
                angle_left: -1.60,
                angle_right: 0.74,
                angle_up: 0.75,
                angle_down: -0.75,
            },
            ..optics
        };
        let (_, fallback_views) = build_stereo_views_with_optics(hmd, Some(&degenerate_opt));
        assert_eq!(fallback_views[0].fov, LEFT_EYE_FOV);
        assert_eq!(fallback_views[1].fov, RIGHT_EYE_FOV);
    }
}
