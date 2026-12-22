use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::{size_of, transmute};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::ptr;

use ash::vk::{self, Handle as _};
use openxr_sys::Handle as _;
use openxr_sys::platform::{
    VkDevice, VkDeviceCreateInfo, VkGetInstanceProcAddr, VkInstance, VkInstanceCreateInfo,
    VkPhysicalDevice, VkResult,
};
use openxr_sys::{
    ApplicationInfo, CURRENT_API_VERSION, CURRENT_LOADER_RUNTIME_VERSION,
    CompositionLayerBaseHeader, CompositionLayerFlags, CompositionLayerProjection,
    CompositionLayerProjectionView, EnvironmentBlendMode, Extent2Di, FormFactor, Fovf,
    FrameBeginInfo, FrameEndInfo, FrameState, FrameWaitInfo, GraphicsBindingVulkanKHR,
    GraphicsRequirementsVulkanKHR, Instance, InstanceCreateFlags, InstanceCreateInfo,
    NegotiateLoaderInfo, NegotiateRuntimeRequest, Offset2Di, Rect2Di, ReferenceSpaceCreateInfo,
    ReferenceSpaceType, Result as XrResult, Session, SessionBeginInfo, SessionCreateFlags,
    SessionCreateInfo, Space, Swapchain, SwapchainCreateFlags, SwapchainCreateInfo,
    SwapchainImageAcquireInfo, SwapchainImageBaseHeader, SwapchainImageReleaseInfo,
    SwapchainImageVulkanKHR, SwapchainImageWaitInfo, SwapchainSubImage, SwapchainUsageFlags,
    SystemGetInfo, SystemId, Version, ViewConfigurationType, VulkanDeviceCreateInfoKHR,
    VulkanGraphicsDeviceGetInfoKHR, VulkanInstanceCreateInfoKHR, pfn,
};
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_agent::video_encoder::VideoCodecProfile;
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use tokio::sync::{mpsc, oneshot};

use crate::bitstream_verifier::LocalBitstreamVerifierSink;
use crate::harness::*;
use crate::vk_upload_rig::{ClientVkUploadRig, spawn_openxr_zero_copy_consumer};

// =============================================================================
// 测试 4：真实 Vulkan OpenXR 客户端 (`libopenxr_pico.so`) -> 异步 `VkQueue SYNC_FD`
//         经 `SCM_RIGHTS` 发往隔离 `pico-agent` -> GPU 预处理 + `Deferred` 回收 ->
//         VulkanVideoBackend (H.264 / HEVC-8 / HEVC-10) -> `ffmpeg` 逐帧解码校验
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_vulkan_openxr_zero_copy_sync_fd_h264_hevc8_hevc10_e2e() {
    let _gpu_guard = GPU_E2E_LOCK.lock().await;
    let Ok(server_probe_ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过真实 OpenXR 零拷贝端到端测试");
        return;
    };
    if server_probe_ctx.video_encode_queue_family().is_none()
        || !server_probe_ctx.supports_sync_fd_semaphore()
    {
        eprintln!("[skip] 当前 GPU 缺少 Vulkan Video 编码队列族或 SYNC_FD 扩展");
        return;
    }
    if !LocalBitstreamVerifierSink::ffmpeg_available() {
        eprintln!("[skip] 缺少 ffmpeg，跳过解码校验");
        return;
    }
    drop(server_probe_ctx);

    let dmabuf_fds_before = count_fds_matching("dmabuf");
    let sync_fds_before = count_fds_matching("sync_file");

    let cdylib_path = locate_or_build_cdylib();
    let temp = tempfile::tempdir().expect("创建隔离 TempDir 失败");
    let runtime_paths = RuntimePaths::from_dir(temp.path().join("pico-rs"));

    let (frame_tx, frame_rx) = mpsc::channel(32);
    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(temp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        env: Vec::new(),
    };
    cfg.swapchain_alloc_mode = SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 };
    cfg.frame_consume_mode = FrameConsumeMode::Deferred;
    cfg.audio_backend = Some(Box::new(NullAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
    cfg.tray_backend = Some(Box::new(NullTrayBackend));
    cfg.openxr_frame_tx = Some(frame_tx);
    cfg.shm_name = format!("pico-m2a-oxr-e2e-{}", std::process::id());

    let agent = start_agent_runtime(cfg)
        .await
        .expect("启动隔离 pico-agent 运行时失败");
    let control_tx = agent.control_tx.clone();

    let src_w = 640u32;
    let src_h = 360u32;
    let dst_w = 512u32;
    let dst_h = 288u32;
    let frames_per_codec = 5u32; // 超过 3 槽 Swapchain，实证 Deferred 回收复用零卡死

    let profiles = [
        (VideoCodecProfile::H264, "OpenXR-H.264-8bit"),
        (VideoCodecProfile::Hevc8Bit, "OpenXR-HEVC-8bit"),
        (VideoCodecProfile::Hevc10Bit, "OpenXR-HEVC-10bit"),
    ];
    let total_expected_frames = frames_per_codec as usize * profiles.len();

    let (all_consumed_tx, all_consumed_rx) = oneshot::channel::<()>();

    // 启动服务端 GPU 预处理 + 三种编码器消费任务（收到帧 -> 等 SYNC_FD -> GPU 读完触发 Deferred 回收 -> 硬编）
    // 启动服务端 GPU 预处理 + 三种编码器消费任务（收到帧 -> 等 SYNC_FD -> GPU 读完触发 Deferred 回收 -> 硬编）
    let consumer_handle = spawn_openxr_zero_copy_consumer(
        frame_rx,
        control_tx.clone(),
        profiles,
        frames_per_codec,
        dst_w,
        dst_h,
        all_consumed_tx,
    );
    let runtime_dir = runtime_paths.base_dir().to_path_buf();
    let client_handle = tokio::task::spawn_blocking(move || {
        let prev_rt = std::env::var_os(ENV_RUNTIME_DIR);
        let prev_sock = std::env::var_os("PICO_OPENXR_SOCKET");
        unsafe {
            std::env::remove_var("PICO_OPENXR_SOCKET");
            std::env::set_var(ENV_RUNTIME_DIR, &runtime_dir);
        }

        let lib = unsafe { libloading::Library::new(&cdylib_path) }
            .expect("加载真实 libopenxr_pico.so 失败");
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
        assert_eq!(rt_req.runtime_api_version, CURRENT_API_VERSION);
        let gipa = rt_req.get_instance_proc_addr.unwrap();

        let mut raw_create_inst: Option<pfn::VoidFunction> = None;
        assert_eq!(
            unsafe {
                gipa(
                    Instance::NULL,
                    c"xrCreateInstance".as_ptr(),
                    &raw mut raw_create_inst,
                )
            },
            XrResult::SUCCESS
        );
        let xr_create_instance: pfn::CreateInstance =
            unsafe { transmute(raw_create_inst.unwrap()) };

        let exts = [c"XR_KHR_vulkan_enable2".as_ptr()];
        let inst_ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: fixed_cstr::<128>("pico-m2a-gpu-e2e"),
                application_version: 1,
                engine_name: fixed_cstr::<128>("pico-rs"),
                engine_version: 2,
                api_version: Version::new(1, 0, 0),
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: exts.len() as u32,
            enabled_extension_names: exts.as_ptr(),
        };
        let mut xr_inst = Instance::NULL;
        assert_eq!(
            unsafe { xr_create_instance(&raw const inst_ci, &raw mut xr_inst) },
            XrResult::SUCCESS
        );

        let load = |name: &CStr| -> pfn::VoidFunction {
            let mut f: Option<pfn::VoidFunction> = None;
            assert_eq!(
                unsafe { gipa(xr_inst, name.as_ptr(), &raw mut f) },
                XrResult::SUCCESS,
                "加载 {name:?} 失败"
            );
            f.unwrap()
        };

        let xr_get_system: pfn::GetSystem = unsafe { transmute(load(c"xrGetSystem")) };
        let xr_get_vk_reqs2: pfn::GetVulkanGraphicsRequirements2KHR =
            unsafe { transmute(load(c"xrGetVulkanGraphicsRequirements2KHR")) };
        let xr_create_vk_inst: pfn::CreateVulkanInstanceKHR =
            unsafe { transmute(load(c"xrCreateVulkanInstanceKHR")) };
        let xr_get_vk_phys2: pfn::GetVulkanGraphicsDevice2KHR =
            unsafe { transmute(load(c"xrGetVulkanGraphicsDevice2KHR")) };
        let xr_create_vk_dev: pfn::CreateVulkanDeviceKHR =
            unsafe { transmute(load(c"xrCreateVulkanDeviceKHR")) };
        let xr_create_session: pfn::CreateSession = unsafe { transmute(load(c"xrCreateSession")) };
        let xr_begin_session: pfn::BeginSession = unsafe { transmute(load(c"xrBeginSession")) };
        let xr_create_ref_space: pfn::CreateReferenceSpace =
            unsafe { transmute(load(c"xrCreateReferenceSpace")) };
        let xr_create_swapchain: pfn::CreateSwapchain =
            unsafe { transmute(load(c"xrCreateSwapchain")) };
        let xr_enum_sc_imgs: pfn::EnumerateSwapchainImages =
            unsafe { transmute(load(c"xrEnumerateSwapchainImages")) };
        let xr_acquire_sc: pfn::AcquireSwapchainImage =
            unsafe { transmute(load(c"xrAcquireSwapchainImage")) };
        let xr_wait_sc: pfn::WaitSwapchainImage =
            unsafe { transmute(load(c"xrWaitSwapchainImage")) };
        let xr_release_sc: pfn::ReleaseSwapchainImage =
            unsafe { transmute(load(c"xrReleaseSwapchainImage")) };
        let xr_wait_frame: pfn::WaitFrame = unsafe { transmute(load(c"xrWaitFrame")) };
        let xr_begin_frame: pfn::BeginFrame = unsafe { transmute(load(c"xrBeginFrame")) };
        let xr_end_frame: pfn::EndFrame = unsafe { transmute(load(c"xrEndFrame")) };
        let xr_destroy_sc: pfn::DestroySwapchain =
            unsafe { transmute(load(c"xrDestroySwapchain")) };
        let xr_destroy_space: pfn::DestroySpace = unsafe { transmute(load(c"xrDestroySpace")) };
        let xr_destroy_session: pfn::DestroySession =
            unsafe { transmute(load(c"xrDestroySession")) };
        let xr_destroy_instance: pfn::DestroyInstance =
            unsafe { transmute(load(c"xrDestroyInstance")) };

        let mut sys_id = SystemId::NULL;
        let sys_info = SystemGetInfo {
            ty: SystemGetInfo::TYPE,
            next: ptr::null(),
            form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
        };
        assert_eq!(
            unsafe { xr_get_system(xr_inst, &raw const sys_info, &raw mut sys_id) },
            XrResult::SUCCESS
        );
        let mut vk_reqs = GraphicsRequirementsVulkanKHR {
            ty: GraphicsRequirementsVulkanKHR::TYPE,
            next: ptr::null_mut(),
            min_api_version_supported: Version::new(0, 0, 0),
            max_api_version_supported: Version::new(0, 0, 0),
        };
        assert_eq!(
            unsafe { xr_get_vk_reqs2(xr_inst, sys_id, &raw mut vk_reqs) },
            XrResult::SUCCESS
        );

        // 通过 XR_KHR_vulkan_enable2 让 libopenxr_pico.so 注入必需跨厂商外部显存/信号量扩展并创建真实 Vulkan 设备
        let entry = unsafe { ash::Entry::load() }.expect("客户端加载 Vulkan Loader 失败");
        let raw_gipa: VkGetInstanceProcAddr =
            unsafe { transmute(entry.static_fn().get_instance_proc_addr) };
        let vk_app = vk::ApplicationInfo::default()
            .application_name(c"pico-m2a-client")
            .engine_name(c"pico-rs")
            .api_version(vk::API_VERSION_1_2);
        let vk_inst_ci = vk::InstanceCreateInfo::default().application_info(&vk_app);
        let xr_vk_inst_ci = VulkanInstanceCreateInfoKHR {
            ty: VulkanInstanceCreateInfoKHR::TYPE,
            next: ptr::null(),
            system_id: sys_id,
            create_flags: openxr_sys::VulkanInstanceCreateFlagsKHR::EMPTY,
            pfn_get_instance_proc_addr: Some(raw_gipa),
            vulkan_create_info: (&raw const vk_inst_ci).cast::<VkInstanceCreateInfo>(),
            vulkan_allocator: ptr::null(),
        };
        let mut raw_vk_inst: VkInstance = ptr::null();
        let mut vk_rc: VkResult = 0;
        assert_eq!(
            unsafe {
                xr_create_vk_inst(
                    xr_inst,
                    &raw const xr_vk_inst_ci,
                    &raw mut raw_vk_inst,
                    &raw mut vk_rc,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(vk_rc, 0);
        let ash_inst = unsafe {
            ash::Instance::load(
                entry.static_fn(),
                vk::Instance::from_raw(raw_vk_inst as u64),
            )
        };

        let get_dev_info = VulkanGraphicsDeviceGetInfoKHR {
            ty: VulkanGraphicsDeviceGetInfoKHR::TYPE,
            next: ptr::null(),
            system_id: sys_id,
            vulkan_instance: raw_vk_inst,
        };
        let mut raw_vk_phys: VkPhysicalDevice = ptr::null();
        assert_eq!(
            unsafe { xr_get_vk_phys2(xr_inst, &raw const get_dev_info, &raw mut raw_vk_phys) },
            XrResult::SUCCESS
        );
        let ash_phys = vk::PhysicalDevice::from_raw(raw_vk_phys as u64);

        let q_props = unsafe { ash_inst.get_physical_device_queue_family_properties(ash_phys) };
        let qf_idx = q_props
            .iter()
            .position(|p| {
                p.queue_flags
                    .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::TRANSFER)
            })
            .expect("客户端 GPU 未找到图形队列族") as u32;
        let q_prio = [1.0f32];
        let q_cis = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qf_idx)
            .queue_priorities(&q_prio)];
        let vk_dev_ci = vk::DeviceCreateInfo::default().queue_create_infos(&q_cis);
        let xr_vk_dev_ci = VulkanDeviceCreateInfoKHR {
            ty: VulkanDeviceCreateInfoKHR::TYPE,
            next: ptr::null(),
            system_id: sys_id,
            create_flags: openxr_sys::VulkanDeviceCreateFlagsKHR::EMPTY,
            pfn_get_instance_proc_addr: Some(raw_gipa),
            vulkan_physical_device: raw_vk_phys,
            vulkan_create_info: (&raw const vk_dev_ci).cast::<VkDeviceCreateInfo>(),
            vulkan_allocator: ptr::null(),
        };
        let mut raw_vk_dev: VkDevice = ptr::null();
        assert_eq!(
            unsafe {
                xr_create_vk_dev(
                    xr_inst,
                    &raw const xr_vk_dev_ci,
                    &raw mut raw_vk_dev,
                    &raw mut vk_rc,
                )
            },
            XrResult::SUCCESS
        );
        assert_eq!(vk_rc, 0);
        let ash_dev = unsafe {
            ash::Device::load(ash_inst.fp_v1_0(), vk::Device::from_raw(raw_vk_dev as u64))
        };
        let ash_queue = unsafe { ash_dev.get_device_queue(qf_idx, 0) };

        let gfx_binding = GraphicsBindingVulkanKHR {
            ty: GraphicsBindingVulkanKHR::TYPE,
            next: ptr::null(),
            instance: raw_vk_inst,
            physical_device: raw_vk_phys,
            device: raw_vk_dev,
            queue_family_index: qf_idx,
            queue_index: 0,
        };
        let sess_ci = SessionCreateInfo {
            ty: SessionCreateInfo::TYPE,
            next: (&raw const gfx_binding).cast::<c_void>(),
            create_flags: SessionCreateFlags::EMPTY,
            system_id: sys_id,
        };
        let mut sess = Session::NULL;
        assert_eq!(
            unsafe { xr_create_session(xr_inst, &raw const sess_ci, &raw mut sess) },
            XrResult::SUCCESS
        );

        let begin_info = SessionBeginInfo {
            ty: SessionBeginInfo::TYPE,
            next: ptr::null(),
            primary_view_configuration_type: ViewConfigurationType::PRIMARY_STEREO,
        };
        assert_eq!(
            unsafe { xr_begin_session(sess, &raw const begin_info) },
            XrResult::SUCCESS
        );

        let ref_ci = ReferenceSpaceCreateInfo {
            ty: ReferenceSpaceCreateInfo::TYPE,
            next: ptr::null(),
            reference_space_type: ReferenceSpaceType::LOCAL,
            pose_in_reference_space: identity_xr_pose(),
        };
        let mut local_space = Space::NULL;
        assert_eq!(
            unsafe { xr_create_ref_space(sess, &raw const ref_ci, &raw mut local_space) },
            XrResult::SUCCESS
        );

        // 创建 3 槽零拷贝 Swapchain（R8G8B8A8_UNORM，sample_count=1，array_size=1）
        let sc_ci = SwapchainCreateInfo {
            ty: SwapchainCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: SwapchainCreateFlags::EMPTY,
            usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT | SwapchainUsageFlags::TRANSFER_DST,
            format: vk::Format::R8G8B8A8_UNORM.as_raw() as i64,
            sample_count: 1,
            width: src_w,
            height: src_h,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        };
        let mut sc = Swapchain::NULL;
        assert_eq!(
            unsafe { xr_create_swapchain(sess, &raw const sc_ci, &raw mut sc) },
            XrResult::SUCCESS
        );

        let mut img_count = 0u32;
        assert_eq!(
            unsafe { xr_enum_sc_imgs(sc, 0, &raw mut img_count, ptr::null_mut()) },
            XrResult::SUCCESS
        );
        assert_eq!(img_count, 3, "服务端应下发 3 槽零拷贝 Vulkan Swapchain");
        let mut sc_imgs = vec![
            SwapchainImageVulkanKHR {
                ty: SwapchainImageVulkanKHR::TYPE,
                next: ptr::null_mut(),
                image: 0,
            };
            img_count as usize
        ];
        assert_eq!(
            unsafe {
                xr_enum_sc_imgs(
                    sc,
                    img_count,
                    &raw mut img_count,
                    sc_imgs.as_mut_ptr().cast::<SwapchainImageBaseHeader>(),
                )
            },
            XrResult::SUCCESS
        );
        assert!(sc_imgs.iter().all(|i| i.image != 0));

        let mut rig = ClientVkUploadRig::new(
            &ash_inst,
            ash_phys,
            ash_dev.clone(),
            qf_idx,
            ash_queue,
            src_w,
            src_h,
            4,
        );

        for frame_i in 0..total_expected_frames as u32 {
            let mut fstate = FrameState {
                ty: FrameState::TYPE,
                next: ptr::null_mut(),
                predicted_display_time: openxr_sys::Time::from_nanos(0),
                predicted_display_period: openxr_sys::Duration::from_nanos(0),
                should_render: openxr_sys::Bool32::from_raw(0),
            };
            let wait_info = FrameWaitInfo {
                ty: FrameWaitInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_wait_frame(sess, &raw const wait_info, &raw mut fstate) },
                XrResult::SUCCESS
            );
            let fbegin = FrameBeginInfo {
                ty: FrameBeginInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_begin_frame(sess, &raw const fbegin) },
                XrResult::SUCCESS
            );

            let mut slot_idx = 0u32;
            let acq_info = SwapchainImageAcquireInfo {
                ty: SwapchainImageAcquireInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_acquire_sc(sc, &raw const acq_info, &raw mut slot_idx) },
                XrResult::SUCCESS,
                "xrAcquireSwapchainImage 在槽位处于 InFlightConsumer 时应预约返回索引 (frame={frame_i})"
            );

            let wait_sc_info = SwapchainImageWaitInfo {
                ty: SwapchainImageWaitInfo::TYPE,
                next: ptr::null(),
                timeout: openxr_sys::Duration::from_nanos(5_000_000_000),
            };
            assert_eq!(
                unsafe { xr_wait_sc(sc, &raw const wait_sc_info) },
                XrResult::SUCCESS
            );

            // 在客户端真实 VkQueue 上异步写入四象限校验图（绝不 vkQueueWaitIdle！）
            let rgba = build_four_quadrant_rgba(src_w, src_h, frame_i);
            let vk_img = vk::Image::from_raw(sc_imgs[slot_idx as usize].image);
            rig.submit_async_pattern_render(vk_img, &rgba);

            let rel_info = SwapchainImageReleaseInfo {
                ty: SwapchainImageReleaseInfo::TYPE,
                next: ptr::null(),
            };
            assert_eq!(
                unsafe { xr_release_sc(sc, &raw const rel_info) },
                XrResult::SUCCESS
            );

            let proj_views = [CompositionLayerProjectionView {
                ty: CompositionLayerProjectionView::TYPE,
                next: ptr::null(),
                pose: identity_xr_pose(),
                fov: Fovf {
                    angle_left: -0.8,
                    angle_right: 0.8,
                    angle_up: 0.8,
                    angle_down: -0.8,
                },
                sub_image: SwapchainSubImage {
                    swapchain: sc,
                    image_rect: Rect2Di {
                        offset: Offset2Di { x: 0, y: 0 },
                        extent: Extent2Di {
                            width: src_w as i32,
                            height: src_h as i32,
                        },
                    },
                    image_array_index: 0,
                },
            }];
            let proj_layer = CompositionLayerProjection {
                ty: CompositionLayerProjection::TYPE,
                next: ptr::null(),
                layer_flags: CompositionLayerFlags::EMPTY,
                space: local_space,
                view_count: proj_views.len() as u32,
                views: proj_views.as_ptr(),
            };
            let layer_ptrs = [(&raw const proj_layer).cast::<CompositionLayerBaseHeader>()];
            let end_info = FrameEndInfo {
                ty: FrameEndInfo::TYPE,
                next: ptr::null(),
                display_time: fstate.predicted_display_time,
                environment_blend_mode: EnvironmentBlendMode::OPAQUE,
                layer_count: layer_ptrs.len() as u32,
                layers: layer_ptrs.as_ptr(),
            };
            assert_eq!(
                unsafe { xr_end_frame(sess, &raw const end_info) },
                XrResult::SUCCESS
            );
        }

        // 等待服务端消费线程完成全部帧的 GPU 读取与 Deferred 槽位归还，再销毁客户端 Swapchain 与 Session
        all_consumed_rx
            .blocking_recv()
            .expect("等待服务端完成全部帧消费失败");

        // 先销毁上传器和 OpenXR 资源
        drop(rig);
        assert_eq!(unsafe { xr_destroy_sc(sc) }, XrResult::SUCCESS);
        assert_eq!(unsafe { xr_destroy_space(local_space) }, XrResult::SUCCESS);
        assert_eq!(unsafe { xr_destroy_session(sess) }, XrResult::SUCCESS);
        assert_eq!(unsafe { xr_destroy_instance(xr_inst) }, XrResult::SUCCESS);

        unsafe {
            let _ = ash_dev.device_wait_idle();
            ash_dev.destroy_device(None);
            ash_inst.destroy_instance(None);
        }

        unsafe {
            match prev_rt {
                Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
                None => std::env::remove_var(ENV_RUNTIME_DIR),
            }
            if let Some(v) = prev_sock {
                std::env::set_var("PICO_OPENXR_SOCKET", v);
            }
        }
    });

    client_handle.await.expect("OpenXR 客户端线程异常");
    let (results, sync_fd_total, deferred_total) =
        consumer_handle.await.expect("服务端 GPU 编码消费线程异常");

    assert_eq!(sync_fd_total, total_expected_frames);
    assert_eq!(deferred_total, total_expected_frames);
    assert_eq!(results.len(), 3);

    for (profile, label, sink, expected_cnt) in results {
        let decoded = sink
            .verify_with_ffmpeg()
            .unwrap_or_else(|e| panic!("[{label}] ffmpeg 解码失败: {e}"));
        eprintln!(
            "[{label}] SYNC_FD->GPU->encode={} pkts ({} bytes), ffmpeg={} frames, {}x{}, pix_fmt={}",
            sink.packet_count(),
            sink.total_bytes(),
            decoded.frames.len(),
            decoded.decoded_width,
            decoded.decoded_height,
            decoded.decoded_pix_fmt
        );
        assert_eq!(decoded.frames.len(), expected_cnt);
        assert_eq!(decoded.decoded_width, dst_w);
        assert_eq!(decoded.decoded_height, dst_h);
        if profile.is_10bit() {
            assert!(decoded.decoded_pix_fmt.contains("10"));
        } else {
            assert!(!decoded.decoded_pix_fmt.contains("10"));
        }
        assert_quadrant_colors(&decoded.frames[0], &format!("{label}-f0"));
        assert_quadrant_colors(
            decoded.frames.last().unwrap(),
            &format!("{label}-f{}", expected_cnt - 1),
        );
    }

    // 确认服务端托管 OpenXR FD 已全部释放归零
    let (fd_tx, fd_rx) = oneshot::channel();
    agent
        .control_tx
        .send(RuntimeControlCommand::QueryHeldOpenXrFds(fd_tx))
        .await
        .unwrap();
    assert_eq!(fd_rx.await.unwrap(), 0, "服务端不应残留未释放的 OpenXR FD");

    agent.shutdown().await;

    let dmabuf_fds_after = count_fds_matching("dmabuf");
    let sync_fds_after = count_fds_matching("sync_file");
    eprintln!(
        "[openxr_zero_copy_e2e] FD audit after full client+agent shutdown: dmabuf {dmabuf_fds_before}->{dmabuf_fds_after}, sync_file {sync_fds_before}->{sync_fds_after}"
    );
    assert_eq!(
        dmabuf_fds_after, dmabuf_fds_before,
        "DMA-BUF FD 发生泄漏: before={dmabuf_fds_before}, after={dmabuf_fds_after}"
    );
    assert_eq!(
        sync_fds_after, sync_fds_before,
        "SYNC_FD (sync_file) 发生泄漏: before={sync_fds_before}, after={sync_fds_after}"
    );
}

// =============================================================================
// 测试 4b（xrizer / Proton 对齐回归）：真实 Vulkan 1.0 + XR_KHR_vulkan_enable (v1) 客户端
//         按 xrGetVulkanInstanceExtensionsKHR / xrGetVulkanDeviceExtensionsKHR 建设备，
//         验证不含 DMA-BUF/DRM modifier、含 dedicated_allocation / get_memory_requirements2，
//         且可零拷贝导入服务端 OPAQUE_FD 3 槽 Swapchain 并零 FD 泄漏退出
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_vulkan_1_0_xrizer_legacy_enable_opaque_fd_swapchain_e2e() {
    let _gpu_guard = GPU_E2E_LOCK.lock().await;
    let Ok(server_probe_ctx) = VulkanGpuContext::new_default() else {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过 Vulkan 1.0 XR_KHR_vulkan_enable 回归测试");
        return;
    };
    drop(server_probe_ctx);

    let cdylib_path = locate_or_build_cdylib();
    let temp = tempfile::tempdir().expect("创建隔离 TempDir 失败");
    let runtime_paths = RuntimePaths::from_dir(temp.path().join("pico-rs"));

    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    cfg.config_file_path = Some(temp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        env: Vec::new(),
    };
    cfg.swapchain_alloc_mode = SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 };
    cfg.frame_consume_mode = FrameConsumeMode::Immediate;
    cfg.audio_backend = Some(Box::new(NullAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
    cfg.tray_backend = Some(Box::new(NullTrayBackend));
    cfg.shm_name = format!("pico-m2a-vk10-e2e-{}", std::process::id());

    let agent = start_agent_runtime(cfg)
        .await
        .expect("启动隔离 pico-agent 运行时失败");
    let control_tx = agent.control_tx.clone();
    let runtime_dir = runtime_paths.base_dir().to_path_buf();

    let client_handle = tokio::task::spawn_blocking(move || {
        let prev_rt = std::env::var_os(ENV_RUNTIME_DIR);
        let prev_sock = std::env::var_os("PICO_OPENXR_SOCKET");
        unsafe {
            std::env::remove_var("PICO_OPENXR_SOCKET");
            std::env::set_var(ENV_RUNTIME_DIR, &runtime_dir);
        }

        let lib = unsafe { libloading::Library::new(&cdylib_path) }
            .expect("加载真实 libopenxr_pico.so 失败");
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

        let mut raw_create_inst: Option<pfn::VoidFunction> = None;
        assert_eq!(
            unsafe {
                gipa(
                    Instance::NULL,
                    c"xrCreateInstance".as_ptr(),
                    &raw mut raw_create_inst,
                )
            },
            XrResult::SUCCESS
        );
        let xr_create_instance: pfn::CreateInstance =
            unsafe { transmute(raw_create_inst.unwrap()) };

        let exts = [c"XR_KHR_vulkan_enable".as_ptr()];
        let inst_ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: fixed_cstr::<128>("xrizer-vk10-compat"),
                application_version: 1,
                engine_name: fixed_cstr::<128>("pico-rs"),
                engine_version: 2,
                api_version: Version::new(1, 0, 0),
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: exts.len() as u32,
            enabled_extension_names: exts.as_ptr(),
        };
        let mut xr_inst = Instance::NULL;
        assert_eq!(
            unsafe { xr_create_instance(&raw const inst_ci, &raw mut xr_inst) },
            XrResult::SUCCESS
        );

        let load = |name: &CStr| -> pfn::VoidFunction {
            let mut f: Option<pfn::VoidFunction> = None;
            assert_eq!(
                unsafe { gipa(xr_inst, name.as_ptr(), &raw mut f) },
                XrResult::SUCCESS,
                "加载 {name:?} 失败"
            );
            f.unwrap()
        };

        let xr_get_system: pfn::GetSystem = unsafe { transmute(load(c"xrGetSystem")) };
        let xr_get_vk_reqs: pfn::GetVulkanGraphicsRequirementsKHR =
            unsafe { transmute(load(c"xrGetVulkanGraphicsRequirementsKHR")) };
        let xr_get_vk_inst_exts: pfn::GetVulkanInstanceExtensionsKHR =
            unsafe { transmute(load(c"xrGetVulkanInstanceExtensionsKHR")) };
        let xr_get_vk_dev_exts: pfn::GetVulkanDeviceExtensionsKHR =
            unsafe { transmute(load(c"xrGetVulkanDeviceExtensionsKHR")) };
        let xr_get_vk_phys: pfn::GetVulkanGraphicsDeviceKHR =
            unsafe { transmute(load(c"xrGetVulkanGraphicsDeviceKHR")) };
        let xr_create_session: pfn::CreateSession = unsafe { transmute(load(c"xrCreateSession")) };
        let xr_create_swapchain: pfn::CreateSwapchain =
            unsafe { transmute(load(c"xrCreateSwapchain")) };
        let xr_enum_sc_imgs: pfn::EnumerateSwapchainImages =
            unsafe { transmute(load(c"xrEnumerateSwapchainImages")) };
        let xr_destroy_sc: pfn::DestroySwapchain =
            unsafe { transmute(load(c"xrDestroySwapchain")) };
        let xr_destroy_session: pfn::DestroySession =
            unsafe { transmute(load(c"xrDestroySession")) };
        let xr_destroy_instance: pfn::DestroyInstance =
            unsafe { transmute(load(c"xrDestroyInstance")) };

        let mut sys_id = SystemId::NULL;
        let sys_info = SystemGetInfo {
            ty: SystemGetInfo::TYPE,
            next: ptr::null(),
            form_factor: FormFactor::HEAD_MOUNTED_DISPLAY,
        };
        assert_eq!(
            unsafe { xr_get_system(xr_inst, &raw const sys_info, &raw mut sys_id) },
            XrResult::SUCCESS
        );

        let mut vk_reqs = GraphicsRequirementsVulkanKHR {
            ty: GraphicsRequirementsVulkanKHR::TYPE,
            next: ptr::null_mut(),
            min_api_version_supported: Version::new(0, 0, 0),
            max_api_version_supported: Version::new(0, 0, 0),
        };
        assert_eq!(
            unsafe { xr_get_vk_reqs(xr_inst, sys_id, &raw mut vk_reqs) },
            XrResult::SUCCESS
        );
        assert_eq!(vk_reqs.min_api_version_supported, Version::new(1, 0, 0));

        // 严格复刻 xrizer::new_temporary：仅启用 xrGetVulkanInstanceExtensionsKHR 返回扩展 + VK_API_VERSION_1_0
        let mut inst_ext_len = 0u32;
        assert_eq!(
            unsafe {
                xr_get_vk_inst_exts(xr_inst, sys_id, 0, &raw mut inst_ext_len, ptr::null_mut())
            },
            XrResult::SUCCESS
        );
        let mut inst_ext_buf = vec![0 as c_char; inst_ext_len as usize];
        assert_eq!(
            unsafe {
                xr_get_vk_inst_exts(
                    xr_inst,
                    sys_id,
                    inst_ext_len,
                    &raw mut inst_ext_len,
                    inst_ext_buf.as_mut_ptr(),
                )
            },
            XrResult::SUCCESS
        );
        let inst_ext_str = unsafe { CStr::from_ptr(inst_ext_buf.as_ptr()) }
            .to_str()
            .unwrap();
        let inst_ext_cstrs: Vec<CString> = inst_ext_str
            .split_ascii_whitespace()
            .map(|s| CString::new(s).unwrap())
            .collect();
        let inst_ext_ptrs: Vec<*const c_char> = inst_ext_cstrs.iter().map(|s| s.as_ptr()).collect();

        let entry = unsafe { ash::Entry::load() }.expect("加载 Vulkan Loader 失败");
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"xrizer-vk10-compat")
            .api_version(vk::API_VERSION_1_0);
        let ash_inst = unsafe {
            entry
                .create_instance(
                    &vk::InstanceCreateInfo::default()
                        .application_info(&app_info)
                        .enabled_extension_names(&inst_ext_ptrs),
                    None,
                )
                .expect("创建 Vulkan 1.0 实例失败")
        };

        let mut raw_vk_phys: VkPhysicalDevice = ptr::null();
        assert_eq!(
            unsafe {
                xr_get_vk_phys(
                    xr_inst,
                    sys_id,
                    ash_inst.handle().as_raw() as VkInstance,
                    &raw mut raw_vk_phys,
                )
            },
            XrResult::SUCCESS
        );
        assert!(!raw_vk_phys.is_null());
        let ash_phys = vk::PhysicalDevice::from_raw(raw_vk_phys as u64);

        // 查询并仅启用 xrGetVulkanDeviceExtensionsKHR 返回的设备扩展
        let mut dev_ext_len = 0u32;
        assert_eq!(
            unsafe {
                xr_get_vk_dev_exts(xr_inst, sys_id, 0, &raw mut dev_ext_len, ptr::null_mut())
            },
            XrResult::SUCCESS
        );
        let mut dev_ext_buf = vec![0 as c_char; dev_ext_len as usize];
        assert_eq!(
            unsafe {
                xr_get_vk_dev_exts(
                    xr_inst,
                    sys_id,
                    dev_ext_len,
                    &raw mut dev_ext_len,
                    dev_ext_buf.as_mut_ptr(),
                )
            },
            XrResult::SUCCESS
        );
        let dev_ext_str = unsafe { CStr::from_ptr(dev_ext_buf.as_ptr()) }
            .to_str()
            .unwrap();
        let dev_ext_tokens: Vec<&str> = dev_ext_str.split_ascii_whitespace().collect();
        assert!(dev_ext_tokens.contains(&"VK_KHR_dedicated_allocation"));
        assert!(dev_ext_tokens.contains(&"VK_KHR_get_memory_requirements2"));
        assert!(!dev_ext_tokens.contains(&"VK_EXT_external_memory_dma_buf"));
        assert!(!dev_ext_tokens.contains(&"VK_EXT_image_drm_format_modifier"));

        let dev_ext_cstrs: Vec<CString> = dev_ext_tokens
            .iter()
            .map(|s| CString::new(*s).unwrap())
            .collect();
        let dev_ext_ptrs: Vec<*const c_char> = dev_ext_cstrs.iter().map(|s| s.as_ptr()).collect();

        let q_props = unsafe { ash_inst.get_physical_device_queue_family_properties(ash_phys) };
        let qf_idx = q_props
            .iter()
            .position(|p| p.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .expect("未找到图形队列族") as u32;
        let q_prio = [1.0f32];
        let q_cis = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qf_idx)
            .queue_priorities(&q_prio)];
        let ash_dev = unsafe {
            ash_inst
                .create_device(
                    ash_phys,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&q_cis)
                        .enabled_extension_names(&dev_ext_ptrs),
                    None,
                )
                .expect("使用 xrGetVulkanDeviceExtensionsKHR 清单创建 Vulkan 1.0 设备失败")
        };

        let gfx_binding = GraphicsBindingVulkanKHR {
            ty: GraphicsBindingVulkanKHR::TYPE,
            next: ptr::null(),
            instance: ash_inst.handle().as_raw() as VkInstance,
            physical_device: raw_vk_phys,
            device: ash_dev.handle().as_raw() as VkDevice,
            queue_family_index: qf_idx,
            queue_index: 0,
        };
        let sess_ci = SessionCreateInfo {
            ty: SessionCreateInfo::TYPE,
            next: (&raw const gfx_binding).cast::<c_void>(),
            create_flags: SessionCreateFlags::EMPTY,
            system_id: sys_id,
        };
        let mut sess = Session::NULL;
        assert_eq!(
            unsafe { xr_create_session(xr_inst, &raw const sess_ci, &raw mut sess) },
            XrResult::SUCCESS
        );

        let sc_ci = SwapchainCreateInfo {
            ty: SwapchainCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: SwapchainCreateFlags::EMPTY,
            usage_flags: SwapchainUsageFlags::COLOR_ATTACHMENT | SwapchainUsageFlags::TRANSFER_DST,
            format: vk::Format::R8G8B8A8_SRGB.as_raw() as i64,
            sample_count: 1,
            width: 512,
            height: 512,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        };
        let mut sc = Swapchain::NULL;
        assert_eq!(
            unsafe { xr_create_swapchain(sess, &raw const sc_ci, &raw mut sc) },
            XrResult::SUCCESS,
            "Vulkan 1.0 (xrizer 模式) 导入服务端 OPAQUE_FD Swapchain 必须成功"
        );

        let mut img_count = 0u32;
        assert_eq!(
            unsafe { xr_enum_sc_imgs(sc, 0, &raw mut img_count, ptr::null_mut()) },
            XrResult::SUCCESS
        );
        assert_eq!(img_count, 3);
        let mut sc_imgs = vec![
            SwapchainImageVulkanKHR {
                ty: SwapchainImageVulkanKHR::TYPE,
                next: ptr::null_mut(),
                image: 0,
            };
            img_count as usize
        ];
        assert_eq!(
            unsafe {
                xr_enum_sc_imgs(
                    sc,
                    img_count,
                    &raw mut img_count,
                    sc_imgs.as_mut_ptr().cast::<SwapchainImageBaseHeader>(),
                )
            },
            XrResult::SUCCESS
        );
        assert!(sc_imgs.iter().all(|img| img.image != 0));

        assert_eq!(unsafe { xr_destroy_sc(sc) }, XrResult::SUCCESS);
        assert_eq!(unsafe { xr_destroy_session(sess) }, XrResult::SUCCESS);
        assert_eq!(unsafe { xr_destroy_instance(xr_inst) }, XrResult::SUCCESS);

        unsafe {
            let _ = ash_dev.device_wait_idle();
            ash_dev.destroy_device(None);
            ash_inst.destroy_instance(None);
        }

        unsafe {
            match prev_rt {
                Some(v) => std::env::set_var(ENV_RUNTIME_DIR, v),
                None => std::env::remove_var(ENV_RUNTIME_DIR),
            }
            if let Some(v) = prev_sock {
                std::env::set_var("PICO_OPENXR_SOCKET", v);
            }
        }
    });

    client_handle
        .await
        .expect("Vulkan 1.0 xrizer 兼容客户端线程异常");

    let (fd_tx, fd_rx) = oneshot::channel();
    control_tx
        .send(RuntimeControlCommand::QueryHeldOpenXrFds(fd_tx))
        .await
        .unwrap();
    assert_eq!(fd_rx.await.unwrap(), 0, "服务端不应残留未释放的 OpenXR FD");

    agent.shutdown().await;
}
