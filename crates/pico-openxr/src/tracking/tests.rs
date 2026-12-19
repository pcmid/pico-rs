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
        (default_views[1].pose.position.x - default_views[0].pose.position.x - DEFAULT_IPD_METERS)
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
        flags: OPTICAL_FLAG_FOV_VALID | OPTICAL_FLAG_IPD_VALID | OPTICAL_FLAG_VIEW_LOCATIONS_VALID,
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
            (seen_l[0] - expected_ax_l).abs() < 1e-6 && (seen_l[1] - expected_ay_l).abs() < 1e-6,
            "left eye angular mismatch for target {target:?}: got {seen_l:?}, expected [{expected_ax_l}, {expected_ay_l}]"
        );
        assert!(
            (seen_r[0] - expected_ax_r).abs() < 1e-6 && (seen_r[1] - expected_ay_r).abs() < 1e-6,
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
