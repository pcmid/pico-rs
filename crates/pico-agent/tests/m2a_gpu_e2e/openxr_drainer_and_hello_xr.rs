use std::ffi::c_void;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::io::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ash::vk;
use pico_agent::capabilities::PhysicalDisplayInfo;
use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::gpu_vulkan::VulkanGpuContext;
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{AgentRuntimeConfig, RuntimeControlCommand, start_agent_runtime};
use pico_ipc::render::{
    AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest, CreateSwapchainRequest,
    DestroySessionRequest, DestroySwapchainRequest, EndFrameRequest, FrameSyncDesc,
    ProjectionLayerDesc, ProjectionViewDesc, ReleaseSwapchainImageRequest, RenderClientError,
    RenderIpcClient, RenderRpcError, SwapchainSubImageRect, WaitFrameRequest,
    WaitSwapchainImageRequest,
};
use pico_ipc::runtime_dir::{ENV_RUNTIME_DIR, RuntimePaths};
use tokio::sync::{mpsc, oneshot};

use crate::harness::*;

// =============================================================================
// 测试 7（P0-1 回归）：默认生产配置 `AgentRuntimeConfig::production` 后台异步排空，
//                      连续 >= 8 帧含真实内核 `sync_fd`(eventfd) 不死锁、不提前释放、零 FD 泄漏
// =============================================================================

fn create_nonblock_eventfd() -> OwnedFd {
    let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(raw >= 0, "创建测试 eventfd 失败");
    unsafe { OwnedFd::from_raw_fd(raw) }
}

fn signal_eventfd(fd: &OwnedFd) {
    let val: u64 = 1;
    let n = unsafe { libc::write(fd.as_raw_fd(), (&raw const val).cast::<c_void>(), 8) };
    assert_eq!(n, 8, "写入测试 eventfd 失败");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_default_openxr_drainer_handles_10plus_frames_with_sync_fd_zero_leak() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("run"));
    let mut cfg = AgentRuntimeConfig::production(runtime_paths.clone());
    // 严格保留 `AgentRuntimeConfig::production` 默认的：
    // - `frame_consume_mode == FrameConsumeMode::DeferredAutoDrain`
    // - `swapchain_alloc_mode == SwapchainAllocMode::VulkanOrHeadless { slot_count: 3 }`
    // - `openxr_frame_tx == None`
    assert_eq!(cfg.frame_consume_mode, FrameConsumeMode::DeferredAutoDrain);
    assert!(cfg.openxr_frame_tx.is_none());

    // 仅做宿主机安全隔离（绝不触碰 ~/.config、宿主机 SHM、托盘或网络广播）
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        env: Vec::new(),
    };
    cfg.shm_name = format!("pico-m2a-p01-{}", std::process::id());
    cfg.audio_backend = Some(Box::new(NullAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
    cfg.tray_backend = Some(Box::new(NullTrayBackend));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo::headless_fallback()]);

    let baseline_eventfds = count_fds_matching("eventfd");
    let handle = start_agent_runtime(cfg)
        .await
        .expect("启动生产默认配置 runtime 失败");
    let sock_path = handle.runtime_paths.openxr_socket();
    let ctrl_tx = handle.control_tx.clone();

    let client_res = tokio::task::spawn_blocking(move || {
        let mut client = RenderIpcClient::new(
            UnixStream::connect(&sock_path).expect("连接隔离 openxr.sock 失败"),
        );
        let (sess_ok, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0u8; 16],
                },
                &[],
            )
            .expect("CreateSession 失败");
        let sid = sess_ok.session_id;

        let (sc_ok, sc_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sid,
                    width: 512,
                    height: 512,
                    format: vk::Format::R8G8B8A8_SRGB.as_raw() as u32,
                    array_size: 1,
                    sample_count: 1,
                    usage_flags: 0x10,
                },
                &[],
            )
            .expect("CreateSwapchain 失败");
        assert_eq!(
            sc_ok.backing.slot_count(),
            3,
            "生产默认配置应为 3 槽 Swapchain"
        );
        drop(sc_fds);
        let sc_id = sc_ok.swapchain_id;

        let submit_one_frame = |client: &mut RenderIpcClient, sync_fd: &OwnedFd| -> u32 {
            let (acq, _) = client
                .call(
                    &AcquireSwapchainImageRequest {
                        session_id: sid,
                        swapchain_id: sc_id,
                    },
                    &[],
                )
                .expect("AcquireSwapchainImage 失败");
            let slot_idx = acq.slot_index;
            let (wait_ok, _) = client
                .call(
                    &WaitSwapchainImageRequest {
                        session_id: sid,
                        swapchain_id: sc_id,
                        timeout_ns: 3_000_000_000,
                    },
                    &[],
                )
                .expect("WaitSwapchainImage 失败");
            assert!(
                !wait_ok.timed_out,
                "WaitSwapchainImage 应在超时内等到槽位归还"
            );
            client
                .call(
                    &ReleaseSwapchainImageRequest {
                        session_id: sid,
                        swapchain_id: sc_id,
                    },
                    &[],
                )
                .expect("ReleaseSwapchainImage 失败");
            let (wf, _) = client
                .call(&WaitFrameRequest { session_id: sid }, &[])
                .expect("WaitFrame 失败");
            client
                .call(&BeginFrameRequest { session_id: sid }, &[])
                .expect("BeginFrame 失败");
            let (ef, _) = client
                .call(
                    &EndFrameRequest {
                        session_id: sid,
                        display_time: wf.predicted_display_time,
                        layers: vec![ProjectionLayerDesc {
                            views: vec![ProjectionViewDesc {
                                sub_image: SwapchainSubImageRect {
                                    swapchain_id: sc_id,
                                    array_index: 0,
                                    x: 0,
                                    y: 0,
                                    width: 512,
                                    height: 512,
                                },
                                orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                                position_xyz: [0.0, 0.0, 0.0],
                                fov_radians: [-0.8, 0.8, 0.8, -0.8],
                            }],
                            render_head_pose: None,
                        }],
                        sync: FrameSyncDesc {
                            has_acquire_fence_fd: true,
                            timeline_semaphore_value: None,
                        },
                    },
                    &[sync_fd.as_fd()],
                )
                .expect("EndFrame 失败");
            assert_eq!(ef.in_flight_slots, vec![(sc_id, slot_idx)]);
            slot_idx
        };

        // 阶段 A：用 3 个未触发的 eventfd 填满全部 3 槽，验证后台排空器绝不会在 sync_fd 就绪前提前释放槽位为可写
        let held_fences = [
            create_nonblock_eventfd(),
            create_nonblock_eventfd(),
            create_nonblock_eventfd(),
        ];
        for fence in &held_fences {
            submit_one_frame(&mut client, fence);
        }
        std::thread::sleep(Duration::from_millis(40));
        let (reserved_acq, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .expect("3 槽均处于 InFlightConsumer 时 AcquireSwapchainImage 应预约最早在途槽位");
        let (poll_wait, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 0,
                },
                &[],
            )
            .expect("WaitSwapchainImage(timeout=0) RPC 应正常应答");
        assert_eq!(poll_wait.slot_index, reserved_acq.slot_index);
        assert!(
            poll_wait.timed_out,
            "sync_fd 尚未触发就绪前，后台排空器绝不可提前将槽位归还为可写"
        );
        assert!(
            matches!(
                client.call(
                    &ReleaseSwapchainImageRequest {
                        session_id: sid,
                        swapchain_id: sc_id,
                    },
                    &[],
                ),
                Err(RenderClientError::Server(
                    RenderRpcError::InvalidSlotTransition { .. }
                ))
            ),
            "WaitSwapchainImage 超时未就绪时禁止提前 ReleaseSwapchainImage"
        );

        // 依次触发前 3 帧的 sync_fd，模拟 GPU 完成渲染写入，并完成刚才已预约槽位的第 4 帧提交流程
        for fence in &held_fences {
            signal_eventfd(fence);
        }
        drop(held_fences);
        let (waited_after_signal, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 3_000_000_000,
                },
                &[],
            )
            .expect("sync_fd 触发后 WaitSwapchainImage 失败");
        assert!(!waited_after_signal.timed_out);
        client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .expect("ReleaseSwapchainImage 失败");
        let (wf_4, _) = client
            .call(&WaitFrameRequest { session_id: sid }, &[])
            .unwrap();
        client
            .call(&BeginFrameRequest { session_id: sid }, &[])
            .unwrap();
        let fence_4 = create_nonblock_eventfd();
        signal_eventfd(&fence_4);
        client
            .call(
                &EndFrameRequest {
                    session_id: sid,
                    display_time: wf_4.predicted_display_time,
                    layers: vec![ProjectionLayerDesc {
                        views: vec![ProjectionViewDesc {
                            sub_image: SwapchainSubImageRect {
                                swapchain_id: sc_id,
                                array_index: 0,
                                x: 0,
                                y: 0,
                                width: 512,
                                height: 512,
                            },
                            orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                            position_xyz: [0.0, 0.0, 0.0],
                            fov_radians: [-0.8, 0.8, 0.8, -0.8],
                        }],
                        render_head_pose: None,
                    }],
                    sync: FrameSyncDesc {
                        has_acquire_fence_fd: true,
                        timeline_semaphore_value: None,
                    },
                },
                &[fence_4.as_fd()],
            )
            .expect("第 4 帧 EndFrame 失败");

        // 阶段 B：连续提交 10 帧（累计 13 帧 >= 8 帧），每帧带异步触发的内核 eventfd，确认全程零死锁
        let mut signal_threads = Vec::new();
        for _ in 0..10u32 {
            let fence = create_nonblock_eventfd();
            submit_one_frame(&mut client, &fence);
            signal_threads.push(std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(4));
                signal_eventfd(&fence);
            }));
        }
        for th in signal_threads {
            th.join().unwrap();
        }

        // 等最后几帧后台排空完成后干净销毁 Swapchain 与 Session
        std::thread::sleep(Duration::from_millis(50));
        client
            .call(
                &DestroySwapchainRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .expect("DestroySwapchain 失败");
        client
            .call(&DestroySessionRequest { session_id: sid }, &[])
            .expect("DestroySession 失败");
    })
    .await;
    client_res.expect("OpenXR 客户端线程 panic");

    // 确认服务端已无任何滞留的 OpenXR 槽位/FD
    let (tx, rx) = oneshot::channel();
    ctrl_tx
        .send(RuntimeControlCommand::QueryHeldOpenXrFds(tx))
        .await
        .unwrap();
    let held_fds = rx.await.unwrap();
    assert_eq!(held_fds, 0, "销毁会话后服务端持有 OpenXR FD 应清零");

    handle.shutdown().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let after_eventfds = count_fds_matching("eventfd");
    assert!(
        after_eventfds <= baseline_eventfds + 2,
        "关闭后本进程 eventfd 存在泄漏: baseline={baseline_eventfds}, after={after_eventfds}"
    );
    eprintln!(
        "[p0_1_prod_drainer] verified 13 frames with real kernel sync_fd(eventfd), held_fds=0, eventfds {baseline_eventfds}->{after_eventfds}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hello_xr_vulkan2_runs_smoothly_across_in_flight_consumer_slots() {
    let _serial = GPU_E2E_LOCK.lock().await;
    let hello_xr_bin = Path::new("/usr/bin/hello_xr");
    if !hello_xr_bin.is_file() {
        eprintln!("[skip] 未安装 /usr/bin/hello_xr，跳过真实 hello_xr -g Vulkan2 验证");
        return;
    }
    if VulkanGpuContext::new_default().is_err() {
        eprintln!("[skip] 无可用 Vulkan GPU，跳过真实 hello_xr -g Vulkan2 验证");
        return;
    }

    let cdylib_path = locate_or_build_cdylib();
    let temp = tempfile::tempdir().expect("创建隔离 TempDir 失败");
    let runtime_paths = RuntimePaths::from_dir(temp.path().join("pico-rs"));
    let isolated_cfg_home = temp.path().join("xdg-config");
    fs::create_dir_all(&isolated_cfg_home).unwrap();

    let manifest_path = temp.path().join("openxr_pico_manifest.json");
    let manifest_json = serde_json::json!({
        "file_format_version": "1.0.0",
        "runtime": {
            "name": "pico-rs",
            "library_path": cdylib_path.to_str().expect("cdylib 路径非 UTF-8"),
        }
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest_json).unwrap(),
    )
    .unwrap();

    let (frame_tx, mut frame_rx) = mpsc::channel(16);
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
    cfg.openxr_frame_tx = Some(frame_tx);
    cfg.audio_backend = Some(Box::new(NullAudioBackend));
    cfg.clipboard_backend = Some(Box::new(NullClipboardBackend));
    cfg.tray_backend = Some(Box::new(NullTrayBackend));
    cfg.physical_displays_override = Some(vec![PhysicalDisplayInfo::headless_fallback()]);
    cfg.shm_name = format!("pico-hello-xr-vk2-{}", std::process::id());

    let agent = start_agent_runtime(cfg)
        .await
        .expect("启动隔离 pico-agent 运行时失败");
    let shm_writer = Arc::clone(&agent.shm_writer);
    let control_tx = agent.control_tx.clone();

    // 持续发布 90Hz 有效 HMD 位姿，驱动 hello_xr 进入双目 Swapchain 渲染提交分支
    let pose_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pose_stop_bg = Arc::clone(&pose_stop);
    let pose_task = tokio::spawn(async move {
        let session_gen = 1u64;
        shm_writer.set_session_gen(session_gen);
        shm_writer.update_link_telemetry(0, 2_000, 11_111_111);
        while !pose_stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            let pose = pico_ipc::shm::PoseFrameData {
                sample_time: pico_ipc::time::MonotonicNs::now(),
                hmd: pico_ipc::shm::MotionPoseState {
                    pose: pico_ipc::shm::Posef {
                        orientation: pico_ipc::shm::Quatf {
                            x: 0.0,
                            y: 0.0,
                            z: 0.0,
                            w: 1.0,
                        },
                        position: pico_ipc::shm::Vec3f {
                            x: 0.0,
                            y: 1.6,
                            z: 0.0,
                        },
                    },
                    flags: 0x0F,
                    ..Default::default()
                },
                ..Default::default()
            };
            shm_writer.publish_pose(session_gen, &pose);
            tokio::time::sleep(Duration::from_millis(11)).await;
        }
    });

    // 模拟真实 VR 双目编码管线异步消费耗时（等待每帧 GPU sync_fd + ~8ms 编码耗时后归还槽位）
    let consumed_frames = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let consumed_bg = Arc::clone(&consumed_frames);
    let consumer_task = tokio::spawn(async move {
        while let Some(mut submitted) = frame_rx.recv().await {
            if let Some(sync_fd) = submitted.sync_fd.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let mut pfd = libc::pollfd {
                        fd: sync_fd.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    unsafe { libc::poll(&raw mut pfd, 1, 1000) };
                })
                .await;
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
            for (swapchain_id, slot_index) in submitted.in_flight_slots {
                let (reply_tx, reply_rx) = oneshot::channel();
                if control_tx
                    .send(RuntimeControlCommand::CompleteOpenXrConsume {
                        session_id: submitted.session_id,
                        swapchain_id,
                        slot_index,
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = reply_rx.await;
            }
            consumed_bg.fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    });

    let mut child = Command::new(hello_xr_bin)
        .args(["-g", "Vulkan2"])
        .env("XR_RUNTIME_JSON", &manifest_path)
        .env(ENV_RUNTIME_DIR, runtime_paths.base_dir())
        .env("XDG_CONFIG_HOME", &isolated_cfg_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动隔离 /usr/bin/hello_xr -g Vulkan2 失败");

    let target_frames = 24u32;
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut early_exit = None;
    while consumed_frames.load(std::sync::atomic::Ordering::Acquire) < target_frames {
        if let Some(status) = child.try_wait().expect("检查 hello_xr 状态失败") {
            early_exit = Some(status);
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    if early_exit.is_none()
        && let Some(mut stdin) = child.stdin.take()
    {
        use std::io::Write as _;
        let _ = stdin.write_all(b"\n");
        let _ = stdin.flush();
    }

    let output = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .expect("收集 hello_xr 输出失败");

    pose_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    pose_task.abort();
    consumer_task.abort();
    agent.shutdown().await;

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let stderr_str = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout_str}\n{stderr_str}");
    let total_done = consumed_frames.load(std::sync::atomic::Ordering::Acquire);
    eprintln!(
        "[hello_xr_vulkan2] consumed_frames={total_done} status={}\n{combined}",
        output.status
    );

    assert!(
        !combined.contains("XR_ERROR_CALL_ORDER_INVALID"),
        "hello_xr -g Vulkan2 出现 XR_ERROR_CALL_ORDER_INVALID:\n{combined}"
    );
    assert!(
        early_exit.is_none() && output.status.success(),
        "hello_xr -g Vulkan2 异常退出 (status={}):\n{combined}",
        output.status
    );
    assert!(
        total_done >= target_frames,
        "应至少流畅渲染并归还 {target_frames} 帧（跨越 3 槽多轮复用），实际={total_done}"
    );
}
