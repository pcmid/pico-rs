use std::ffi::{CStr, c_char};
use std::mem::{size_of, transmute};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::ptr;
use std::time::Duration;

use openxr_sys::{
    ApplicationInfo, CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION, FormFactor, Handle,
    Instance, InstanceCreateFlags, InstanceCreateInfo, NegotiateLoaderInfo,
    NegotiateRuntimeRequest, Posef as XrPosef, Quaternionf as XrQuaternionf,
    ReferenceSpaceCreateInfo, ReferenceSpaceType, Result as XrResult, Session, SessionBeginInfo,
    SessionCreateFlags, SessionCreateInfo, Space, SystemGetInfo, SystemId, Vector3f as XrVector3f,
    Version, ViewConfigurationType, pfn,
};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use pico_ipc::shm::{
    ControllerInputState, EyeGazeState, HAND_JOINT_COUNT, HandJointSample, HandSkeletonState,
    MotionPoseState, PoseFrameData, Posef, Quatf, Vec2f, Vec3f,
};
use pico_ipc::time::MonotonicNs;
use tokio::sync::oneshot;

use crate::harness::*;
use crate::openxr_cdylib_frame_loop::{
    SwapchainFrameLoopCtx, run_swapchain_and_frame_loop,
    verify_frame_discarded_and_pipelined_wait_frame,
};
use crate::openxr_cdylib_profiles::verify_hand_eye_and_controller_profiles;

// =============================================================================
// 联合场景 2：libloading 动态加载真实 libopenxr_pico.so ↔ 真实 pico-agent openxr.sock + PICOTRK2
// =============================================================================

pub(crate) fn fixed_cstr<const N: usize>(s: &str) -> [c_char; N] {
    let mut buf = [0 as c_char; N];
    for (dst, &b) in buf.iter_mut().take(N - 1).zip(s.as_bytes()) {
        *dst = b as c_char;
    }
    buf
}

pub(crate) fn identity_xr_pose() -> XrPosef {
    XrPosef {
        orientation: XrQuaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: XrVector3f {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    }
}

pub(crate) struct OpenXrFns {
    pub(crate) xr_get_system: pfn::GetSystem,
    pub(crate) xr_create_session: pfn::CreateSession,
    pub(crate) xr_begin_session: pfn::BeginSession,
    pub(crate) xr_destroy_session: pfn::DestroySession,
    pub(crate) xr_destroy_instance: pfn::DestroyInstance,
    pub(crate) xr_create_ref_space: pfn::CreateReferenceSpace,
    pub(crate) xr_create_action_space: pfn::CreateActionSpace,
    pub(crate) xr_locate_space: pfn::LocateSpace,
    pub(crate) xr_destroy_space: pfn::DestroySpace,
    pub(crate) xr_create_swapchain: pfn::CreateSwapchain,
    pub(crate) xr_enum_sc_images: pfn::EnumerateSwapchainImages,
    pub(crate) xr_acquire_sc: pfn::AcquireSwapchainImage,
    pub(crate) xr_wait_sc: pfn::WaitSwapchainImage,
    pub(crate) xr_release_sc: pfn::ReleaseSwapchainImage,
    pub(crate) xr_destroy_sc: pfn::DestroySwapchain,
    pub(crate) xr_wait_frame: pfn::WaitFrame,
    pub(crate) xr_begin_frame: pfn::BeginFrame,
    pub(crate) xr_end_frame: pfn::EndFrame,
    pub(crate) xr_locate_views: pfn::LocateViews,
    pub(crate) xr_string_to_path: pfn::StringToPath,
    pub(crate) xr_create_action_set: pfn::CreateActionSet,
    pub(crate) xr_create_action: pfn::CreateAction,
    pub(crate) xr_suggest_bindings: pfn::SuggestInteractionProfileBindings,
    pub(crate) xr_attach_sets: pfn::AttachSessionActionSets,
    pub(crate) xr_sync_actions: pfn::SyncActions,
    pub(crate) xr_get_bool: pfn::GetActionStateBoolean,
    pub(crate) xr_get_float: pfn::GetActionStateFloat,
    pub(crate) xr_get_vec2: pfn::GetActionStateVector2f,
    pub(crate) xr_get_pose: pfn::GetActionStatePose,
    pub(crate) xr_create_hand_tracker: pfn::CreateHandTrackerEXT,
    pub(crate) xr_locate_hand_joints: pfn::LocateHandJointsEXT,
    pub(crate) xr_destroy_hand_tracker: pfn::DestroyHandTrackerEXT,
}

impl OpenXrFns {
    pub(crate) fn load(gipa: pfn::GetInstanceProcAddr, inst: Instance) -> Self {
        let load = |name: &CStr| -> pfn::VoidFunction {
            let mut f: Option<pfn::VoidFunction> = None;
            assert_eq!(
                unsafe { gipa(inst, name.as_ptr(), &raw mut f) },
                XrResult::SUCCESS,
                "加载 OpenXR 函数 {name:?} 失败"
            );
            f.unwrap()
        };
        unsafe {
            Self {
                xr_get_system: transmute::<pfn::VoidFunction, pfn::GetSystem>(load(c"xrGetSystem")),
                xr_create_session: transmute::<pfn::VoidFunction, pfn::CreateSession>(load(
                    c"xrCreateSession",
                )),
                xr_begin_session: transmute::<pfn::VoidFunction, pfn::BeginSession>(load(
                    c"xrBeginSession",
                )),
                xr_destroy_session: transmute::<pfn::VoidFunction, pfn::DestroySession>(load(
                    c"xrDestroySession",
                )),
                xr_destroy_instance: transmute::<pfn::VoidFunction, pfn::DestroyInstance>(load(
                    c"xrDestroyInstance",
                )),
                xr_create_ref_space: transmute::<pfn::VoidFunction, pfn::CreateReferenceSpace>(
                    load(c"xrCreateReferenceSpace"),
                ),
                xr_create_action_space: transmute::<pfn::VoidFunction, pfn::CreateActionSpace>(
                    load(c"xrCreateActionSpace"),
                ),
                xr_locate_space: transmute::<pfn::VoidFunction, pfn::LocateSpace>(load(
                    c"xrLocateSpace",
                )),
                xr_destroy_space: transmute::<pfn::VoidFunction, pfn::DestroySpace>(load(
                    c"xrDestroySpace",
                )),
                xr_create_swapchain: transmute::<pfn::VoidFunction, pfn::CreateSwapchain>(load(
                    c"xrCreateSwapchain",
                )),
                xr_enum_sc_images: transmute::<pfn::VoidFunction, pfn::EnumerateSwapchainImages>(
                    load(c"xrEnumerateSwapchainImages"),
                ),
                xr_acquire_sc: transmute::<pfn::VoidFunction, pfn::AcquireSwapchainImage>(load(
                    c"xrAcquireSwapchainImage",
                )),
                xr_wait_sc: transmute::<pfn::VoidFunction, pfn::WaitSwapchainImage>(load(
                    c"xrWaitSwapchainImage",
                )),
                xr_release_sc: transmute::<pfn::VoidFunction, pfn::ReleaseSwapchainImage>(load(
                    c"xrReleaseSwapchainImage",
                )),
                xr_destroy_sc: transmute::<pfn::VoidFunction, pfn::DestroySwapchain>(load(
                    c"xrDestroySwapchain",
                )),
                xr_wait_frame: transmute::<pfn::VoidFunction, pfn::WaitFrame>(load(c"xrWaitFrame")),
                xr_begin_frame: transmute::<pfn::VoidFunction, pfn::BeginFrame>(load(
                    c"xrBeginFrame",
                )),
                xr_end_frame: transmute::<pfn::VoidFunction, pfn::EndFrame>(load(c"xrEndFrame")),
                xr_locate_views: transmute::<pfn::VoidFunction, pfn::LocateViews>(load(
                    c"xrLocateViews",
                )),
                xr_string_to_path: transmute::<pfn::VoidFunction, pfn::StringToPath>(load(
                    c"xrStringToPath",
                )),
                xr_create_action_set: transmute::<pfn::VoidFunction, pfn::CreateActionSet>(load(
                    c"xrCreateActionSet",
                )),
                xr_create_action: transmute::<pfn::VoidFunction, pfn::CreateAction>(load(
                    c"xrCreateAction",
                )),
                xr_suggest_bindings: transmute::<
                    pfn::VoidFunction,
                    pfn::SuggestInteractionProfileBindings,
                >(load(
                    c"xrSuggestInteractionProfileBindings",
                )),
                xr_attach_sets: transmute::<pfn::VoidFunction, pfn::AttachSessionActionSets>(load(
                    c"xrAttachSessionActionSets",
                )),
                xr_sync_actions: transmute::<pfn::VoidFunction, pfn::SyncActions>(load(
                    c"xrSyncActions",
                )),
                xr_get_bool: transmute::<pfn::VoidFunction, pfn::GetActionStateBoolean>(load(
                    c"xrGetActionStateBoolean",
                )),
                xr_get_float: transmute::<pfn::VoidFunction, pfn::GetActionStateFloat>(load(
                    c"xrGetActionStateFloat",
                )),
                xr_get_vec2: transmute::<pfn::VoidFunction, pfn::GetActionStateVector2f>(load(
                    c"xrGetActionStateVector2f",
                )),
                xr_get_pose: transmute::<pfn::VoidFunction, pfn::GetActionStatePose>(load(
                    c"xrGetActionStatePose",
                )),
                xr_create_hand_tracker: transmute::<pfn::VoidFunction, pfn::CreateHandTrackerEXT>(
                    load(c"xrCreateHandTrackerEXT"),
                ),
                xr_locate_hand_joints: transmute::<pfn::VoidFunction, pfn::LocateHandJointsEXT>(
                    load(c"xrLocateHandJointsEXT"),
                ),
                xr_destroy_hand_tracker: transmute::<pfn::VoidFunction, pfn::DestroyHandTrackerEXT>(
                    load(c"xrDestroyHandTrackerEXT"),
                ),
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joint_real_openxr_cdylib_and_real_agent_full_frame_loop_profiles_extensions_and_zero_fd_leak()
 {
    let _serial = joint_lock().lock().await;

    let cdylib_path = locate_or_build_cdylib();
    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("pico-rs"));

    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec::disabled();
    cfg.swapchain_alloc_mode = SwapchainAllocMode::HeadlessGpuFd {
        slot_count: 3,
        has_sync_semaphore: true,
    };
    cfg.frame_consume_mode = FrameConsumeMode::Immediate;
    cfg.shm_name = format!("pico-joint-oxr-{}", std::process::id());

    let agent = start_agent_runtime(cfg).await.unwrap();
    let grant = agent.media_gate.grant();

    // 写入完整真实 PICOTRK2 帧（HMD 含线速度/角速度 + 左右手柄 + 26 关节手势 + 眼动追踪）
    let sample_time = MonotonicNs::now();
    let mut left_joints = [HandJointSample::default(); HAND_JOINT_COUNT];
    let mut right_joints = [HandJointSample::default(); HAND_JOINT_COUNT];
    for i in 0..HAND_JOINT_COUNT {
        left_joints[i] = HandJointSample {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: -0.25 + (i as f32) * 0.005,
                    y: 1.25,
                    z: -0.35,
                },
            },
            radius: 0.012,
            flags: 0x0F,
            velocity_flags: 0,
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
        };
        right_joints[i] = HandJointSample {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 0.25 + (i as f32) * 0.005,
                    y: 1.25,
                    z: -0.35,
                },
            },
            radius: 0.012,
            flags: 0x0F,
            velocity_flags: 0,
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
        };
    }

    let pose_frame = PoseFrameData {
        sample_time,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 1.0,
                    y: 1.7,
                    z: -0.5,
                },
            },
            linear_velocity: Vec3f {
                x: 2.0,
                y: 0.0,
                z: 0.0,
            },
            angular_velocity: Vec3f {
                x: 0.0,
                y: 0.5,
                z: 0.0,
            },
            flags: 0x3F,
        },
        left_controller: ControllerInputState {
            motion: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: -0.3,
                        y: 1.2,
                        z: -0.4,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            buttons_pressed: (1 << 0) | (1 << 5) | (1 << 6), // X + Trigger + Grip
            buttons_touched: (1 << 0) | (1 << 5) | (1 << 6),
            thumbstick: Vec2f { x: 0.6, y: -0.4 },
            trigger_value: 0.85,
            grip_value: 0.9,
            active: 1,
            _pad: [0; 7],
        },
        right_controller: ControllerInputState {
            motion: MotionPoseState {
                pose: Posef {
                    orientation: Quatf {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    },
                    position: Vec3f {
                        x: 0.3,
                        y: 1.2,
                        z: -0.4,
                    },
                },
                linear_velocity: Vec3f::default(),
                angular_velocity: Vec3f::default(),
                flags: 0x0F,
            },
            buttons_pressed: (1 << 0) | (1 << 1) | (1 << 5), // A + B + Trigger
            buttons_touched: (1 << 0) | (1 << 1) | (1 << 5),
            thumbstick: Vec2f { x: -0.3, y: 0.7 },
            trigger_value: 0.95,
            grip_value: 0.2,
            active: 1,
            _pad: [0; 7],
        },
        left_hand: HandSkeletonState {
            joints: left_joints,
            active: 1,
            _pad: [0; 7],
        },
        right_hand: HandSkeletonState {
            joints: right_joints,
            active: 1,
            _pad: [0; 7],
        },
        eye_gaze: EyeGazeState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 1.0,
                    y: 1.7,
                    z: -0.6,
                },
            },
            active: 1,
            _pad: [0; 3],
        },
        ..PoseFrameData::default()
    };
    agent
        .shm_writer
        .publish_pose(grant.generation(), &pose_frame);

    let control_tx = agent.control_tx.clone();
    let rt_handle = tokio::runtime::Handle::current();
    let runtime_dir_for_oxr = runtime_paths.base_dir().to_path_buf();
    let state_rx = agent.state_rx.clone();

    tokio::task::spawn_blocking(move || {
        // 仅设置与 pico-agent / pico-gui 统一的 PICO_RS_RUNTIME_DIR，清除 PICO_OPENXR_SOCKET 验证三端路径完全对齐
        let prev_runtime_dir = std::env::var_os(ENV_RUNTIME_DIR);
        let prev_oxr_sock = std::env::var_os("PICO_OPENXR_SOCKET");
        // SAFETY: 持有 `JOINT_LOCK` 互斥，测试进程内独占修改环境变量。
        unsafe {
            std::env::remove_var("PICO_OPENXR_SOCKET");
            std::env::set_var(ENV_RUNTIME_DIR, &runtime_dir_for_oxr);
        }

        // 先加载 cdylib 并记录动态库加载完成后的基准 FD 数量，随后执行 4 轮完整周期校验严格零泄漏
        let lib = unsafe { libloading::Library::new(&cdylib_path) }
            .expect("libloading 加载真实 libopenxr_pico.so 失败");

        let negotiate: libloading::Symbol<'_, pfn::NegotiateLoaderRuntimeInterface> = unsafe {
            lib.get(b"xrNegotiateLoaderRuntimeInterface\0")
                .expect("缺少唯一导出符号 xrNegotiateLoaderRuntimeInterface")
        };

        let loader_info = NegotiateLoaderInfo {
            struct_type: NegotiateLoaderInfo::TYPE,
            struct_version: NegotiateLoaderInfo::VERSION,
            struct_size: size_of::<NegotiateLoaderInfo>(),
            min_interface_version: 1,
            max_interface_version: CURRENT_LOADER_RUNTIME_VERSION as u32,
            min_api_version: Version::new(1, 0, 0),
            max_api_version: Version::new(1, 1, 0xFFFF),
        };
        let mut rt_req = NegotiateRuntimeRequest {
            struct_type: NegotiateRuntimeRequest::TYPE,
            struct_version: NegotiateRuntimeRequest::VERSION,
            struct_size: size_of::<NegotiateRuntimeRequest>(),
            runtime_interface_version: 0,
            runtime_api_version: Version::new(0, 0, 0),
            get_instance_proc_addr: None,
        };
        assert_eq!(
            unsafe { negotiate(&raw const loader_info, &raw mut rt_req) },
            XrResult::SUCCESS
        );
        assert_eq!(rt_req.runtime_api_version, CURRENT_API_VERSION);
        let gipa = rt_req.get_instance_proc_addr.unwrap();

        let mut create_inst_raw: Option<pfn::VoidFunction> = None;
        assert_eq!(
            unsafe { gipa(Instance::NULL, c"xrCreateInstance".as_ptr(), &raw mut create_inst_raw) },
            XrResult::SUCCESS
        );
        let xr_create_instance: pfn::CreateInstance = unsafe { transmute(create_inst_raw.unwrap()) };

        let ext_names = [
            c"XR_MND_headless".as_ptr(),
            c"XR_KHR_convert_timespec_time".as_ptr(),
            c"XR_EXT_hand_tracking".as_ptr(),
            c"XR_EXT_eye_gaze_interaction".as_ptr(),
            c"XR_BD_controller_interaction".as_ptr(),
        ];
        let inst_ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: fixed_cstr::<128>("pico-joint-e2e"),
                application_version: 1,
                engine_name: fixed_cstr::<128>("pico-rs"),
                engine_version: 2,
                api_version: Version::new(1, 0, 0),
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: ext_names.len() as u32,
            enabled_extension_names: ext_names.as_ptr(),
        };

        assert_eq!(count_fds_matching("pico-swapchain-"), 0);
        let baseline_total_fds = count_total_open_fds();

        for round in 0..4u32 {
            let mut inst = Instance::NULL;
            assert_eq!(
                unsafe { xr_create_instance(&raw const inst_ci, &raw mut inst) },
                XrResult::SUCCESS
            );

            let xr = OpenXrFns::load(gipa, inst);
            let OpenXrFns {
                xr_get_system,
                xr_create_session,
                xr_begin_session,
                xr_destroy_session,
                xr_destroy_instance,
                xr_create_ref_space,
                xr_destroy_space,
                xr_destroy_sc,
                ..
            } = xr;

            let mut sys_id = SystemId::NULL;
            let sys_info = SystemGetInfo {
                ty: SystemGetInfo::TYPE,
                next: ptr::null(),
                form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
            };
            assert_eq!(
                unsafe { xr_get_system(inst, &raw const sys_info, &raw mut sys_id) },
                XrResult::SUCCESS
            );

            let mut sess = Session::NULL;
            let sess_ci = SessionCreateInfo {
                ty: SessionCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: SessionCreateFlags::EMPTY,
                system_id: sys_id,
            };
            assert_eq!(
                unsafe { xr_create_session(inst, &raw const sess_ci, &raw mut sess) },
                XrResult::SUCCESS
            );
            assert_eq!(state_rx.borrow().openxr_active_sessions, 1);

            let begin_info = SessionBeginInfo {
                ty: SessionBeginInfo::TYPE,
                next: ptr::null(),
                primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
            };
            assert_eq!(
                unsafe { xr_begin_session(sess, &raw const begin_info) },
                XrResult::SUCCESS
            );

            // 创建 LOCAL 与 VIEW ReferenceSpace
            let mut local_space = Space::NULL;
            let local_ci = ReferenceSpaceCreateInfo {
                ty: ReferenceSpaceCreateInfo::TYPE,
                next: ptr::null(),
                reference_space_type: ReferenceSpaceType::LOCAL,
                pose_in_reference_space: identity_xr_pose(),
            };
            assert_eq!(
                unsafe { xr_create_ref_space(sess, &raw const local_ci, &raw mut local_space) },
                XrResult::SUCCESS
            );

            let mut view_space = Space::NULL;
            let view_ci = ReferenceSpaceCreateInfo {
                ty: ReferenceSpaceCreateInfo::TYPE,
                next: ptr::null(),
                reference_space_type: ReferenceSpaceType::VIEW,
                pose_in_reference_space: identity_xr_pose(),
            };
            assert_eq!(
                unsafe { xr_create_ref_space(sess, &raw const view_ci, &raw mut view_space) },
                XrResult::SUCCESS
            );


            // 第 0 轮完整验证 26 关节手势追踪、眼动追踪与 6 套主流手柄 Profile
            if round == 0 {
                verify_hand_eye_and_controller_profiles(&xr, inst, sess, local_space, sample_time);
            }

            let swapchain = run_swapchain_and_frame_loop(
                &xr,
                SwapchainFrameLoopCtx {
                    sess,
                    local_space,
                    view_space,
                    round,
                    sample_time,
                    rt_handle: &rt_handle,
                    control_tx: &control_tx,
                },
            );

            // 第 0 轮验证 OpenXR 1.0 Section 10.3 标准丢帧（XR_FRAME_DISCARDED）与流水线 xrWaitFrame 状态机
            if round == 0 {
                verify_frame_discarded_and_pipelined_wait_frame(&xr, sess, swapchain, local_space);
            }
            assert_eq!(unsafe { xr_destroy_sc(swapchain) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_space(view_space) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_space(local_space) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_session(sess) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_instance(inst) }, XrResult::SUCCESS);

            // 等待服务端断开清理完成并确认零残留服务端 FD 与零会话
            rt_handle.block_on(async {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let (tx, rx) = oneshot::channel();
                        control_tx
                            .send(RuntimeControlCommand::QueryHeldOpenXrFds(tx))
                            .await
                            .unwrap();
                        if rx.await.unwrap() == 0 && state_rx.borrow().openxr_active_sessions == 0 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                })
                .await
                .expect("销毁后服务端必须释放全部 Swapchain FD 与 OpenXR 会话");
            });
        }

        // 多轮创建销毁完成后：严格核对 /proc/self/fd 客户+服务端零 FD 泄漏
        assert_eq!(
            count_fds_matching("pico-swapchain-"),
            0,
            "存在未释放的 pico-swapchain memfd 泄漏"
        );
        // 等待后台 spawn_blocking 客户端服务线程退出关闭 peer UnixStream
        std::thread::sleep(Duration::from_millis(50));
        let after_total_fds = count_total_open_fds();
        assert_eq!(
            after_total_fds, baseline_total_fds,
            "多轮 OpenXR Swapchain/Session/Instance 生命周期后 /proc/self/fd 总数必须严格回落至基线（before={baseline_total_fds}, after={after_total_fds}）"
        );

        drop(lib);

        // 恢复环境变量
        unsafe {
            match prev_runtime_dir {
                Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
                None => std::env::remove_var(ENV_RUNTIME_DIR),
            }
            if let Some(v) = prev_oxr_sock {
                std::env::set_var("PICO_OPENXR_SOCKET", v);
            }
        }
    })
    .await
    .unwrap();

    drop(grant);
    agent.shutdown().await;
}
