//! `XR_EXT_hand_tracking` 26 关节手势追踪实现（直接透传头显原生关节位姿、半径与速度，不做帧间差分和外推）。

use openxr_sys::{
    Bool32, HandEXT, HandJointLocationEXT, HandJointLocationsEXT, HandJointVelocitiesEXT,
    HandJointVelocityEXT, HandTrackerEXT, Result as XrResult, SpaceLocationFlags,
    SpaceVelocityFlags,
};
use pico_ipc::shm::{HAND_JOINT_COUNT, HandSkeletonState, PoseFrameData};
use pico_ipc::time::MonotonicNs;

use crate::abi::{find_out_next_chain, mut_slice_checked, validate_struct_type};
use crate::tracking::{
    IDENTITY_POSE, POSE_FLAG_ORIENTATION_TRACKED, POSE_FLAG_ORIENTATION_VALID,
    POSE_FLAG_POSITION_TRACKED, POSE_FLAG_POSITION_VALID, ResolvedSpaceState, ZERO_VEC3,
    normalize_quat, pose_relative, quat_conjugate, quat_rotate_vec3, shm_pose_to_xr,
    shm_vec3_to_xr, vec3_cross, vec3_is_finite, vec3_sub,
};

const HAND_VEL_FLAG_LINEAR_VALID: u32 = 1 << 0;
const HAND_VEL_FLAG_ANGULAR_VALID: u32 = 1 << 1;

#[derive(Clone, Debug)]
pub struct HandTrackerState {
    pub handle: HandTrackerEXT,
    pub session_raw: u64,
    pub hand: HandEXT,
}

impl HandTrackerState {
    pub fn new(handle: HandTrackerEXT, session_raw: u64, hand: HandEXT) -> Self {
        Self {
            handle,
            session_raw,
            hand,
        }
    }

    /// 直接将当前追踪帧的 26 关节手势原样转换到 `base_in_world` 参考系（不做未来外推），
    /// 并按需将头显上报的原生关节速度填充到链入的 `HandJointVelocitiesEXT`。
    ///
    /// # Safety
    /// 调用方必须确保 `locations` 及其数组指针与 `next` 链有效。
    pub unsafe fn locate_joints(
        &mut self,
        frame: Option<&PoseFrameData>,
        _target_time: MonotonicNs,
        base_in_world: ResolvedSpaceState,
        locations: &mut HandJointLocationsEXT,
    ) -> XrResult {
        if locations.joint_count != HAND_JOINT_COUNT as u32 {
            return XrResult::ERROR_VALIDATION_FAILURE;
        }
        let Ok(out_joints) =
            (unsafe { mut_slice_checked(locations.joint_locations, locations.joint_count) })
        else {
            return XrResult::ERROR_VALIDATION_FAILURE;
        };

        // 检查 `locations.next` 链是否附带 `HandJointVelocitiesEXT`
        let vel_slice_opt: Option<&mut [HandJointVelocityEXT]> =
            match unsafe { find_out_next_chain(locations.next, HandJointVelocitiesEXT::TYPE) } {
                Ok(Some(node_ptr)) => {
                    let vel_ptr = node_ptr.cast::<HandJointVelocitiesEXT>();
                    if !vel_ptr.is_aligned() {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }
                    // SAFETY: 已校验非空、对齐及 `StructureType`。
                    let vel_struct = unsafe { &mut *vel_ptr };
                    if validate_struct_type(vel_struct.ty, HandJointVelocitiesEXT::TYPE).is_err() {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }
                    if vel_struct.joint_count != HAND_JOINT_COUNT as u32 {
                        return XrResult::ERROR_VALIDATION_FAILURE;
                    }
                    match unsafe {
                        mut_slice_checked(vel_struct.joint_velocities, vel_struct.joint_count)
                    } {
                        Ok(slice) => Some(slice),
                        Err(e) => return e,
                    }
                }
                Ok(None) => None,
                Err(e) => return e,
            };

        let base_valid = base_in_world
            .location_flags
            .contains(SpaceLocationFlags::ORIENTATION_VALID)
            && base_in_world
                .location_flags
                .contains(SpaceLocationFlags::POSITION_VALID);

        let skeleton: Option<&HandSkeletonState> = frame.map(|f| match self.hand {
            HandEXT::LEFT => &f.left_hand,
            HandEXT::RIGHT => &f.right_hand,
            _ => &f.left_hand,
        });

        let (Some(_frame), Some(hand_skel)) = (frame, skeleton) else {
            clear_hand_outputs(locations, out_joints, vel_slice_opt);
            return XrResult::SUCCESS;
        };

        if hand_skel.active == 0 {
            clear_hand_outputs(locations, out_joints, vel_slice_opt);
            return XrResult::SUCCESS;
        }

        if !base_valid {
            clear_hand_outputs(locations, out_joints, vel_slice_opt);
            return XrResult::SUCCESS;
        }

        locations.is_active = Bool32::from_raw(1);

        let inv_base_ori = quat_conjugate(base_in_world.pose.orientation);
        let mut vel_slice_opt = vel_slice_opt;

        for idx in 0..HAND_JOINT_COUNT {
            let sample = &hand_skel.joints[idx];
            let mut flags = SpaceLocationFlags::EMPTY;
            let norm_ori = if (sample.flags & POSE_FLAG_ORIENTATION_VALID) != 0 {
                normalize_quat(sample.pose.orientation)
            } else {
                None
            };
            let pos_valid = (sample.flags & POSE_FLAG_POSITION_VALID) != 0
                && vec3_is_finite(sample.pose.position);
            let ori_tracked =
                norm_ori.is_some() && (sample.flags & POSE_FLAG_ORIENTATION_TRACKED) != 0;
            let pos_tracked = pos_valid && (sample.flags & POSE_FLAG_POSITION_TRACKED) != 0;

            if norm_ori.is_some() {
                flags |= SpaceLocationFlags::ORIENTATION_VALID;
                if ori_tracked {
                    flags |= SpaceLocationFlags::ORIENTATION_TRACKED;
                }
            }
            if pos_valid {
                flags |= SpaceLocationFlags::POSITION_VALID;
                if pos_tracked {
                    flags |= SpaceLocationFlags::POSITION_TRACKED;
                }
            }

            let v_world_opt = if (sample.velocity_flags & HAND_VEL_FLAG_LINEAR_VALID) != 0
                && vec3_is_finite(sample.linear_velocity)
            {
                Some(sample.linear_velocity)
            } else {
                None
            };
            let w_world_opt = if (sample.velocity_flags & HAND_VEL_FLAG_ANGULAR_VALID) != 0
                && vec3_is_finite(sample.angular_velocity)
            {
                Some(sample.angular_velocity)
            } else {
                None
            };

            let joint_ori = norm_ori.unwrap_or(IDENTITY_POSE.orientation);
            let joint_pos = if pos_valid {
                sample.pose.position
            } else {
                ZERO_VEC3
            };

            let joint_world = pico_ipc::shm::Posef {
                orientation: joint_ori,
                position: joint_pos,
            };
            let rel_pose = pose_relative(joint_world, base_in_world.pose);
            let radius = if sample.radius.is_finite() && sample.radius >= 0.0 {
                sample.radius
            } else {
                0.0
            };

            out_joints[idx] = HandJointLocationEXT {
                location_flags: flags,
                pose: shm_pose_to_xr(rel_pose),
                radius,
            };

            if let Some(vel_slice) = vel_slice_opt.as_deref_mut() {
                let mut v_flags = SpaceVelocityFlags::EMPTY;
                let mut lin_vel = ZERO_VEC3;
                let mut ang_vel = ZERO_VEC3;

                if let Some(v_world) = v_world_opt {
                    let mut rel_lin_world = if base_in_world
                        .velocity_flags
                        .contains(SpaceVelocityFlags::LINEAR_VALID)
                    {
                        vec3_sub(v_world, base_in_world.linear_velocity)
                    } else {
                        v_world
                    };
                    if base_in_world
                        .velocity_flags
                        .contains(SpaceVelocityFlags::ANGULAR_VALID)
                        && pos_valid
                    {
                        let r_world = vec3_sub(joint_world.position, base_in_world.pose.position);
                        rel_lin_world = vec3_sub(
                            rel_lin_world,
                            vec3_cross(base_in_world.angular_velocity, r_world),
                        );
                    }
                    lin_vel = quat_rotate_vec3(inv_base_ori, rel_lin_world);
                    v_flags |= SpaceVelocityFlags::LINEAR_VALID;
                }

                if let Some(w_world) = w_world_opt {
                    let rel_ang_world = if base_in_world
                        .velocity_flags
                        .contains(SpaceVelocityFlags::ANGULAR_VALID)
                    {
                        vec3_sub(w_world, base_in_world.angular_velocity)
                    } else {
                        w_world
                    };
                    ang_vel = quat_rotate_vec3(inv_base_ori, rel_ang_world);
                    v_flags |= SpaceVelocityFlags::ANGULAR_VALID;
                }

                vel_slice[idx] = HandJointVelocityEXT {
                    velocity_flags: v_flags,
                    linear_velocity: shm_vec3_to_xr(lin_vel),
                    angular_velocity: shm_vec3_to_xr(ang_vel),
                };
            }
        }

        XrResult::SUCCESS
    }
}

fn clear_hand_outputs(
    locations: &mut HandJointLocationsEXT,
    out_joints: &mut [HandJointLocationEXT],
    vel_slice_opt: Option<&mut [HandJointVelocityEXT]>,
) {
    locations.is_active = Bool32::from_raw(0);
    for j in out_joints.iter_mut() {
        *j = HandJointLocationEXT {
            location_flags: SpaceLocationFlags::EMPTY,
            pose: shm_pose_to_xr(IDENTITY_POSE),
            radius: 0.0,
        };
    }
    if let Some(vel_slice) = vel_slice_opt {
        for v in vel_slice.iter_mut() {
            *v = HandJointVelocityEXT {
                velocity_flags: SpaceVelocityFlags::EMPTY,
                linear_velocity: shm_vec3_to_xr(ZERO_VEC3),
                angular_velocity: shm_vec3_to_xr(ZERO_VEC3),
            };
        }
    }
}
