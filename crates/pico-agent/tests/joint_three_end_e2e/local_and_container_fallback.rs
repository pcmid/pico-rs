use std::ffi::CStr;
use std::fs;
use std::mem::{size_of, transmute};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openxr_sys::{
    ApplicationInfo, CURRENT_LOADER_RUNTIME_VERSION, CompositionLayerBaseHeader,
    CompositionLayerProjection, CompositionLayerProjectionView, EnvironmentBlendMode, Extent2Di,
    FormFactor, FrameEndInfo, FrameState, Handle, Instance, InstanceCreateFlags,
    InstanceCreateInfo, NegotiateLoaderInfo, NegotiateRuntimeRequest, Offset2Di, Rect2Di,
    ReferenceSpaceCreateInfo, ReferenceSpaceType, Result as XrResult, Session, SessionBeginInfo,
    SessionCreateFlags, SessionCreateInfo, Space, SpaceLocation, SpaceLocationFlags, Swapchain,
    SwapchainCreateFlags, SwapchainCreateInfo, SwapchainImageWaitInfo, SwapchainSubImage,
    SwapchainUsageFlags, SystemGetInfo, SystemId, Time, Version, ViewConfigurationType, pfn,
};
use pico_agent::audio::{
    AUDIO_PCM_10MS_BYTES, AudioBridge, AudioGateDecision, build_pipewire_48khz_s16le_pod,
};
use pico_agent::capabilities::probe_host_capabilities;
use pico_agent::clipboard::{
    ClipboardSyncController, LocalClipboardOutcome, RemoteClipboardOutcome,
};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::media_gate::MediaSessionGate;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, start_agent_runtime};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use pico_ipc::shm::{MotionPoseState, PoseFrameData, Posef, Quatf, Vec3f};
use pico_ipc::time::MonotonicNs;
use pico_protocol::clipboard::{ClipboardMimeKind, NormalizedClipboard, RawClipboardCandidate};

use crate::harness::*;
use crate::openxr_cdylib_e2e::{fixed_cstr, identity_xr_pose};

// =============================================================================
// 联合场景 3：本机 HostCapabilities 动态探测、PipeWire 48kHz 世代门禁与 Wayland 剪贴板 4-MIME 防回环
// =============================================================================

#[tokio::test]
async fn joint_local_capabilities_pipewire_gate_and_wayland_clipboard_boundaries() {
    let _serial = joint_lock().lock().await;

    // 1) 本机运行时动态探测 HostCapabilities（不硬编码显卡型号或合成器名，不创建任何 systemd 单元）
    let caps = probe_host_capabilities();
    let json = serde_json::to_string(&caps).unwrap();
    assert!(json.contains("video_and_memory"));
    assert!(json.contains("desktop_portal"));
    assert!(json.contains("direct_display"));

    // 2) PipeWire 48kHz / 2ch / S16LE 格式 Pod 与 MediaSessionGate 世代门禁（不向宿主外放噪音）
    let pod = build_pipewire_48khz_s16le_pod().unwrap();
    assert!(!pod.is_empty());

    let gate = Arc::new(MediaSessionGate::new());
    let writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let stops = Arc::new(Mutex::new(0u32));
    let mut audio = AudioBridge::new(
        Box::new(ProbeAudioBackend {
            virtual_mic_writes: Arc::clone(&writes),
            stop_count: Arc::clone(&stops),
        }),
        Arc::clone(&gate),
    );
    let pcm_10ms = vec![0x5Au8; AUDIO_PCM_10MS_BYTES];

    // 未授权拦截
    assert_eq!(
        audio.ingest_headset_mic_pcm(1, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert!(audio.process_pc_downlink_capture(1, &pcm_10ms).is_empty());
    assert!(writes.lock().unwrap().is_empty());

    // 授权后放行，撤销后立即拦截并停流
    let grant = gate.grant();
    let gen_id = grant.generation();
    audio.set_streaming_active(true, None);
    assert_eq!(
        audio.ingest_headset_mic_pcm(gen_id, &pcm_10ms).unwrap(),
        AudioGateDecision::Allowed
    );
    assert_eq!(
        audio.process_pc_downlink_capture(gen_id, &pcm_10ms).len(),
        1
    );
    assert_eq!(writes.lock().unwrap().len(), 1);

    drop(grant);
    assert_eq!(
        audio.ingest_headset_mic_pcm(gen_id, &pcm_10ms).unwrap(),
        AudioGateDecision::BlockedUnauthorized
    );
    assert!(
        audio
            .process_pc_downlink_capture(gen_id, &pcm_10ms)
            .is_empty()
    );
    assert!(*stops.lock().unwrap() >= 1);

    // 3) Wayland 剪贴板 4-MIME 优先级与防回环边界（注入内存探针，不污染宿主机真实剪贴板）
    let written = Arc::new(Mutex::new(Vec::<NormalizedClipboard>::new()));
    let next_candidates = Arc::new(Mutex::new(Vec::<RawClipboardCandidate>::new()));
    let mut clip = ClipboardSyncController::new(
        Box::new(ProbeClipboardBackend {
            written: Arc::clone(&written),
            next_candidates: Arc::clone(&next_candidates),
        }),
        Arc::clone(&gate),
    );
    clip.set_enabled(true);

    let grant2 = gate.grant();
    let gen2 = grant2.generation();

    let remote_html = NormalizedClipboard {
        kind: ClipboardMimeKind::TextHtml,
        plain_text: "hello".to_owned(),
        data: b"<b>hello</b>".to_vec(),
    };
    let wire_ev = remote_html.to_wire_event().unwrap();
    assert_eq!(
        clip.on_remote_event(gen2, &wire_ev).unwrap(),
        RemoteClipboardOutcome::Applied
    );
    assert_eq!(written.lock().unwrap().len(), 1);

    // 模拟 Wayland 回调读回刚才由远端写入的内容 -> 必须严格抑制回环，绝不回发
    *next_candidates.lock().unwrap() = vec![
        RawClipboardCandidate {
            raw_mime: "text/html".to_owned(),
            plain_text: "hello".to_owned(),
            payload_bytes: b"<b>hello</b>".to_vec(),
        },
        RawClipboardCandidate {
            raw_mime: "text/plain;charset=utf-8".to_owned(),
            plain_text: "hello".to_owned(),
            payload_bytes: Vec::new(),
        },
    ];
    assert_eq!(
        clip.poll_local_change(gen2).unwrap(),
        LocalClipboardOutcome::SuppressedLoopback
    );
    assert_eq!(clip.suppressed_loopback_count(), 1);

    // 本地产生真实新内容（PNG 优先于纯文本）-> 允许发出
    *next_candidates.lock().unwrap() = vec![
        RawClipboardCandidate {
            raw_mime: "text/plain".to_owned(),
            plain_text: "fallback".to_owned(),
            payload_bytes: Vec::new(),
        },
        RawClipboardCandidate {
            raw_mime: "image/png".to_owned(),
            plain_text: String::new(),
            payload_bytes: vec![0x89, 0x50, 0x4E, 0x47],
        },
    ];
    let emitted = clip.poll_local_change(gen2).unwrap();
    assert!(matches!(emitted, LocalClipboardOutcome::EmitToPeer(_)));

    // 撤销授权后立即拦截
    drop(grant2);
    assert_eq!(
        clip.poll_local_change(gen2).unwrap(),
        LocalClipboardOutcome::Blocked
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joint_container_isolated_xdg_runtime_dir_falls_back_to_xdg_state_home_openxr_sock_and_pool()
 {
    use openxr_sys::{
        CompositionLayerFlags, Fovf, FrameBeginInfo, FrameWaitInfo, SwapchainImageAcquireInfo,
        SwapchainImageReleaseInfo,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    let _serial = joint_lock().lock().await;

    let cdylib_path = locate_or_build_cdylib();
    let tmp = tempfile::tempdir().unwrap();
    let host_run_parent = tmp.path().join("host-run");
    fs::create_dir_all(&host_run_parent).unwrap();
    let runtime_paths = RuntimePaths::from_dir(host_run_parent.join("pico-rs"));
    let state_home = tmp.path().join("shared-state");
    let state_paths = RuntimePaths::from_dir(state_home.join("pico-rs"));
    let isolated_container_xdg_run = tmp.path().join("container-empty-run");
    fs::create_dir_all(&isolated_container_xdg_run).unwrap();

    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.openxr_state_paths = Some(state_paths.clone());
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_auto_virtual_display_probe = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec::disabled();
    cfg.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg.swapchain_alloc_mode = SwapchainAllocMode::MetadataOnly { slot_count: 1 };
    cfg.frame_consume_mode = FrameConsumeMode::Deferred;
    cfg.shm_name = format!("pico-container-fallback-{}", std::process::id());

    let agent = start_agent_runtime(cfg).await.unwrap();
    assert!(runtime_paths.openxr_socket().exists());
    assert_eq!(
        agent.openxr_state_socket.as_deref(),
        Some(state_paths.openxr_socket().as_path())
    );
    assert!(state_paths.openxr_socket().exists());
    let state_dir_mode = fs::metadata(state_paths.base_dir())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        state_dir_mode, 0o700,
        "$XDG_STATE_HOME/pico-rs 目录权限必须严格为 0700"
    );

    let grant = agent.media_gate.grant();
    let sample_time = MonotonicNs::now();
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
                    x: 0.42,
                    y: 1.68,
                    z: -0.77,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: 0x0F,
        },
        ..PoseFrameData::default()
    };
    agent
        .shm_writer
        .publish_pose(grant.generation(), &pose_frame);

    let state_home_for_oxr = state_home.clone();
    let container_run_for_oxr = isolated_container_xdg_run.clone();
    let agent_state_rx = agent.state_rx.clone();

    tokio::task::spawn_blocking(move || {
        let prev_oxr_sock = std::env::var_os("PICO_OPENXR_SOCKET");
        let prev_pico_run = std::env::var_os(ENV_RUNTIME_DIR);
        let prev_xdg_run = std::env::var_os("XDG_RUNTIME_DIR");
        let prev_pico_state = std::env::var_os(pico_ipc::runtime_dir::ENV_STATE_DIR);
        let prev_xdg_state = std::env::var_os("XDG_STATE_HOME");

        // 模拟 Steam Pressure Vessel 容器：主 XDG_RUNTIME_DIR 被隔离为空目录，仅共享 XDG_STATE_HOME
        // SAFETY: 持有 `JOINT_LOCK` 互斥，测试进程内独占修改环境变量并在结束前恢复。
        unsafe {
            std::env::remove_var("PICO_OPENXR_SOCKET");
            std::env::remove_var(ENV_RUNTIME_DIR);
            std::env::remove_var(pico_ipc::runtime_dir::ENV_STATE_DIR);
            std::env::set_var("XDG_RUNTIME_DIR", &container_run_for_oxr);
            std::env::set_var("XDG_STATE_HOME", &state_home_for_oxr);
        }

        let test_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let lib = unsafe { libloading::Library::new(&cdylib_path) }
                .expect("libloading 加载真实 libopenxr_pico.so 失败");
            let negotiate: libloading::Symbol<'_, pfn::NegotiateLoaderRuntimeInterface> = unsafe {
                lib.get(b"xrNegotiateLoaderRuntimeInterface\0")
                    .expect("缺少 xrNegotiateLoaderRuntimeInterface")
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
            let gipa = rt_req.get_instance_proc_addr.unwrap();

            let mut create_inst_raw: Option<pfn::VoidFunction> = None;
            assert_eq!(
                unsafe {
                    gipa(
                        Instance::NULL,
                        c"xrCreateInstance".as_ptr(),
                        &raw mut create_inst_raw,
                    )
                },
                XrResult::SUCCESS
            );
            let xr_create_instance: pfn::CreateInstance =
                unsafe { transmute(create_inst_raw.unwrap()) };

            let ext_names = [c"XR_MND_headless".as_ptr()];
            let inst_ci = InstanceCreateInfo {
                ty: InstanceCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: InstanceCreateFlags::EMPTY,
                application_info: ApplicationInfo {
                    application_name: fixed_cstr::<128>("steam-container-fallback"),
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
            let mut inst = Instance::NULL;
            assert_eq!(
                unsafe { xr_create_instance(&raw const inst_ci, &raw mut inst) },
                XrResult::SUCCESS,
                "隔离 XDG_RUNTIME_DIR 下应自动回退连接 $XDG_STATE_HOME/pico-rs/openxr.sock"
            );

            let load = |name: &CStr| -> pfn::VoidFunction {
                let mut f: Option<pfn::VoidFunction> = None;
                assert_eq!(
                    unsafe { gipa(inst, name.as_ptr(), &raw mut f) },
                    XrResult::SUCCESS
                );
                f.unwrap()
            };
            let xr_get_system: pfn::GetSystem = unsafe { transmute(load(c"xrGetSystem")) };
            let xr_create_session: pfn::CreateSession =
                unsafe { transmute(load(c"xrCreateSession")) };
            let xr_begin_session: pfn::BeginSession = unsafe { transmute(load(c"xrBeginSession")) };
            let xr_create_ref_space: pfn::CreateReferenceSpace =
                unsafe { transmute(load(c"xrCreateReferenceSpace")) };
            let xr_locate_space: pfn::LocateSpace = unsafe { transmute(load(c"xrLocateSpace")) };
            let xr_destroy_space: pfn::DestroySpace = unsafe { transmute(load(c"xrDestroySpace")) };
            let xr_create_swapchain: pfn::CreateSwapchain =
                unsafe { transmute(load(c"xrCreateSwapchain")) };
            let xr_acquire_sc: pfn::AcquireSwapchainImage =
                unsafe { transmute(load(c"xrAcquireSwapchainImage")) };
            let xr_wait_sc: pfn::WaitSwapchainImage =
                unsafe { transmute(load(c"xrWaitSwapchainImage")) };
            let xr_release_sc: pfn::ReleaseSwapchainImage =
                unsafe { transmute(load(c"xrReleaseSwapchainImage")) };
            let xr_destroy_sc: pfn::DestroySwapchain =
                unsafe { transmute(load(c"xrDestroySwapchain")) };
            let xr_wait_frame: pfn::WaitFrame = unsafe { transmute(load(c"xrWaitFrame")) };
            let xr_begin_frame: pfn::BeginFrame = unsafe { transmute(load(c"xrBeginFrame")) };
            let xr_end_frame: pfn::EndFrame = unsafe { transmute(load(c"xrEndFrame")) };
            let xr_destroy_session: pfn::DestroySession =
                unsafe { transmute(load(c"xrDestroySession")) };
            let xr_destroy_instance: pfn::DestroyInstance =
                unsafe { transmute(load(c"xrDestroyInstance")) };

            let sys_info = SystemGetInfo {
                ty: SystemGetInfo::TYPE,
                next: ptr::null(),
                form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
            };
            let mut sys_id = SystemId::NULL;
            assert_eq!(
                unsafe { xr_get_system(inst, &raw const sys_info, &raw mut sys_id) },
                XrResult::SUCCESS
            );

            let sess_ci = SessionCreateInfo {
                ty: SessionCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: SessionCreateFlags::EMPTY,
                system_id: sys_id,
            };
            let mut session = Session::NULL;
            assert_eq!(
                unsafe { xr_create_session(inst, &raw const sess_ci, &raw mut session) },
                XrResult::SUCCESS
            );
            assert_eq!(agent_state_rx.borrow().openxr_active_sessions, 1);

            let begin_info = SessionBeginInfo {
                ty: SessionBeginInfo::TYPE,
                next: ptr::null(),
                primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
            };
            assert_eq!(
                unsafe { xr_begin_session(session, &raw const begin_info) },
                XrResult::SUCCESS
            );

            // 验证经 state openxr.sock 下发的 PICOTRK2 SHM 位姿直通正常
            let mut stage = Space::NULL;
            let mut view_space = Space::NULL;
            let stage_ci = ReferenceSpaceCreateInfo {
                ty: ReferenceSpaceCreateInfo::TYPE,
                next: ptr::null(),
                reference_space_type: ReferenceSpaceType::STAGE,
                pose_in_reference_space: identity_xr_pose(),
            };
            let view_ci = ReferenceSpaceCreateInfo {
                ty: ReferenceSpaceCreateInfo::TYPE,
                next: ptr::null(),
                reference_space_type: ReferenceSpaceType::VIEW,
                pose_in_reference_space: identity_xr_pose(),
            };
            assert_eq!(
                unsafe { xr_create_ref_space(session, &raw const stage_ci, &raw mut stage) },
                XrResult::SUCCESS
            );
            assert_eq!(
                unsafe { xr_create_ref_space(session, &raw const view_ci, &raw mut view_space) },
                XrResult::SUCCESS
            );
            let mut loc = SpaceLocation {
                ty: SpaceLocation::TYPE,
                next: ptr::null_mut(),
                location_flags: SpaceLocationFlags::EMPTY,
                pose: identity_xr_pose(),
            };
            assert_eq!(
                unsafe {
                    xr_locate_space(
                        view_space,
                        stage,
                        Time::from_nanos(sample_time.as_ns()),
                        &raw mut loc,
                    )
                },
                XrResult::SUCCESS
            );
            assert!((loc.pose.position.x - 0.42).abs() < 1e-4);
            assert!((loc.pose.position.y - 1.68).abs() < 1e-4);
            assert!((loc.pose.position.z + 0.77).abs() < 1e-4);

            // 锁定单槽位至 InFlightConsumer，使线程 A 阻塞在 xrWaitSwapchainImage（占用主连接），
            // 同时线程 B 并发调用 xrWaitFrame，迫使 RenderIpcPool 经回退 state openxr.sock 建立附加连接！
            let sc_ci = SwapchainCreateInfo {
                ty: SwapchainCreateInfo::TYPE,
                next: ptr::null(),
                create_flags: SwapchainCreateFlags::EMPTY,
                usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT,
                format: 43,
                sample_count: 1,
                width: 64,
                height: 64,
                face_count: 1,
                array_size: 1,
                mip_count: 1,
            };
            let mut sc = Swapchain::NULL;
            assert_eq!(
                unsafe { xr_create_swapchain(session, &raw const sc_ci, &raw mut sc) },
                XrResult::SUCCESS
            );
            let acq_info = SwapchainImageAcquireInfo {
                ty: SwapchainImageAcquireInfo::TYPE,
                next: ptr::null(),
            };
            let mut idx0 = 99u32;
            assert_eq!(
                unsafe { xr_acquire_sc(sc, &raw const acq_info, &raw mut idx0) },
                XrResult::SUCCESS
            );
            let wait_now = SwapchainImageWaitInfo {
                ty: SwapchainImageWaitInfo::TYPE,
                next: ptr::null(),
                timeout: openxr_sys::Duration::from_nanos(10_000_000),
            };
            assert_eq!(unsafe { xr_wait_sc(sc, &raw const wait_now) }, XrResult::SUCCESS);
            let rel_info = SwapchainImageReleaseInfo {
                ty: SwapchainImageReleaseInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(unsafe { xr_release_sc(sc, &raw const rel_info) }, XrResult::SUCCESS);

            let wait_frame_info = FrameWaitInfo {
                ty: FrameWaitInfo::TYPE,
                next: ptr::null(),
            };
            let mut frame_state = FrameState {
                ty: FrameState::TYPE,
                next: ptr::null_mut(),
                predicted_display_time: Time::from_nanos(0),
                predicted_display_period: openxr_sys::Duration::from_nanos(0),
                should_render: openxr_sys::FALSE,
            };
            assert_eq!(
                unsafe { xr_wait_frame(session, &raw const wait_frame_info, &raw mut frame_state) },
                XrResult::SUCCESS
            );
            let begin_frame_info = FrameBeginInfo {
                ty: FrameBeginInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_begin_frame(session, &raw const begin_frame_info) },
                XrResult::SUCCESS
            );
            let sub_img = SwapchainSubImage {
                swapchain: sc,
                image_rect: Rect2Di {
                    offset: Offset2Di { x: 0, y: 0 },
                    extent: Extent2Di {
                        width: 64,
                        height: 64,
                    },
                },
                image_array_index: 0,
            };
            let view = CompositionLayerProjectionView {
                ty: CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: identity_xr_pose(),
                fov: Fovf {
                    angle_left: -0.7,
                    angle_right: 0.7,
                    angle_up: 0.7,
                    angle_down: -0.7,
                },
                sub_image: sub_img,
            };
            let views = [view, view];
            let proj_layer = CompositionLayerProjection {
                ty: CompositionLayerProjection::TYPE,
                next: ptr::null(),
                layer_flags: CompositionLayerFlags::EMPTY,
                space: stage,
                view_count: 2,
                views: views.as_ptr(),
            };
            let layer_ptrs = [&raw const proj_layer as *const CompositionLayerBaseHeader];
            let end_frame_info = FrameEndInfo {
                ty: FrameEndInfo::TYPE,
                next: ptr::null(),
                display_time: frame_state.predicted_display_time,
                environment_blend_mode: EnvironmentBlendMode::OPAQUE,
                layer_count: 1,
                layers: layer_ptrs.as_ptr(),
            };
            assert_eq!(
                unsafe { xr_end_frame(session, &raw const end_frame_info) },
                XrResult::SUCCESS
            );

            // 再次 acquire 唯一槽位（处于 InFlightConsumer），然后线程 A 阻塞等待 300ms 占用主连接
            let mut idx1 = 99u32;
            assert_eq!(
                unsafe { xr_acquire_sc(sc, &raw const acq_info, &raw mut idx1) },
                XrResult::SUCCESS
            );
            let sc_raw = sc.into_raw();
            let waiter = std::thread::spawn(move || {
                let sc_h = Swapchain::from_raw(sc_raw);
                let wait_block = SwapchainImageWaitInfo {
                    ty: SwapchainImageWaitInfo::TYPE,
                    next: ptr::null(),
                    timeout: openxr_sys::Duration::from_nanos(300_000_000),
                };
                unsafe { xr_wait_sc(sc_h, &raw const wait_block) }
            });
            std::thread::sleep(Duration::from_millis(40));

            // 此时主连接正在阻塞等待，并发调用 xrWaitFrame 必然触发 RenderIpcPool 经回退 state openxr.sock 建立附加连接并归属同一逻辑 client_id！
            let mut concurrent_state = FrameState {
                ty: FrameState::TYPE,
                next: ptr::null_mut(),
                predicted_display_time: Time::from_nanos(0),
                predicted_display_period: openxr_sys::Duration::from_nanos(0),
                should_render: openxr_sys::FALSE,
            };
            let t0 = Instant::now();
            assert_eq!(
                unsafe {
                    xr_wait_frame(
                        session,
                        &raw const wait_frame_info,
                        &raw mut concurrent_state,
                    )
                },
                XrResult::SUCCESS,
                "RenderIpcPool 附加连接池必须在仅 XDG_STATE_HOME 回退 socket 可达时正常建连并复用同一逻辑会话"
            );
            assert!(
                t0.elapsed() < Duration::from_millis(200),
                "附加连接并发 RPC 不应被主连接的 300ms xrWaitSwapchainImage 阻塞，实际耗时={:?}",
                t0.elapsed()
            );
            assert_eq!(waiter.join().unwrap(), XrResult::TIMEOUT_EXPIRED);

            assert_eq!(unsafe { xr_destroy_sc(sc) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_space(view_space) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_space(stage) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_session(session) }, XrResult::SUCCESS);
            assert_eq!(unsafe { xr_destroy_instance(inst) }, XrResult::SUCCESS);
        }));

        // SAFETY: 恢复测试前环境变量。
        unsafe {
            match prev_oxr_sock {
                Some(v) => std::env::set_var("PICO_OPENXR_SOCKET", v),
                None => std::env::remove_var("PICO_OPENXR_SOCKET"),
            }
            match prev_pico_run {
                Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
                None => std::env::remove_var(ENV_RUNTIME_DIR),
            }
            match prev_xdg_run {
                Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
                None => std::env::remove_var("XDG_RUNTIME_DIR"),
            }
            match prev_pico_state {
                Some(v) => std::env::set_var(pico_ipc::runtime_dir::ENV_STATE_DIR, v),
                None => std::env::remove_var(pico_ipc::runtime_dir::ENV_STATE_DIR),
            }
            match prev_xdg_state {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
        }

        if let Err(payload) = test_res {
            std::panic::resume_unwind(payload);
        }
    })
    .await
    .unwrap();

    drop(grant);
    agent.shutdown().await;
    assert!(
        !runtime_paths.openxr_socket().exists(),
        "停服时必须清理主 runtime openxr.sock"
    );
    assert!(
        !state_paths.openxr_socket().exists(),
        "停服时必须同步清理 $XDG_STATE_HOME/pico-rs/openxr.sock"
    );
}
