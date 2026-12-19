use std::os::unix::io::AsFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::time::Duration;

use crate::harness::{count_fds_matching, test_runtime_config};
use pico_agent::openxr_ipc::{FrameConsumeMode, SwapchainAllocMode};
use pico_agent::runtime::{RuntimeControlCommand, start_agent_runtime};
use pico_ipc::render::{
    AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest, CreateSwapchainRequest,
    DestroySessionRequest, DestroySwapchainRequest, EndFrameRequest, FrameSyncDesc,
    ProjectionLayerDesc, ProjectionViewDesc, ReleaseSwapchainImageRequest, RenderClientError,
    RenderHandshakeRequest, RenderIpcClient, RenderRpcError, SwapchainBacking,
    SwapchainSubImageRect, WaitFrameRequest, WaitSwapchainImageRequest,
};
use pico_ipc::runtime_dir::RuntimePaths;
use pico_ipc::shm::TrackingShmReader;
use pico_ipc::version::IpcVersion;
use tokio::sync::oneshot;

// =============================================================================
// 2. openxr.sock RenderRpc 四态 SwapchainSlotTracker、非法顺序报错与 SCM_RIGHTS 零 FD 泄漏
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openxr_sock_render_rpc_four_state_tracker_errors_and_scm_rights_zero_fd_leak() {
    // 校验 OpenXR 1.x API 版本常量及 libloading 正常加载系统共享库（防止编译期与 ABI 脱节）
    assert_eq!(openxr_sys::CURRENT_API_VERSION.major(), 1);
    let _vk_probe = unsafe { libloading::Library::new("libvulkan.so.1") };

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_runtime_config(&tmp);
    cfg.swapchain_alloc_mode = SwapchainAllocMode::HeadlessGpuFd {
        slot_count: 2,
        has_sync_semaphore: true,
    };
    cfg.frame_consume_mode = FrameConsumeMode::Deferred;

    let agent = start_agent_runtime(cfg).await.unwrap();
    let openxr_sock = agent.runtime_paths.openxr_socket();
    let control_tx = agent.control_tx.clone();

    assert_eq!(count_fds_matching("pico-swapchain-"), 0);

    let sock_for_client = openxr_sock.clone();
    let ctrl_for_client = control_tx.clone();
    let rt_handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        let stream = StdUnixStream::connect(&sock_for_client).unwrap();
        let mut client = RenderIpcClient::new(stream);

        let (hs_ok, hs_fds) = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "openxr-agent-test".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .unwrap();
        assert_eq!(hs_ok.negotiated_version, IpcVersion::CURRENT);
        assert_eq!(hs_fds.len(), 1);
        let _shm_reader = TrackingShmReader::from_readonly_fd(hs_fds[0].as_fd()).unwrap();

        let (sess_ok, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x42; 16],
                },
                &[],
            )
            .unwrap();
        let sid = sess_ok.session_id;

        let (sc_ok, sc_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sid,
                    width: 512,
                    height: 512,
                    format: 43,
                    array_size: 1,
                    sample_count: 1,
                    usage_flags: 1,
                },
                &[],
            )
            .unwrap();
        let sc_id = sc_ok.swapchain_id;
        assert!(matches!(
            sc_ok.backing,
            SwapchainBacking::ImportedGpuImages {
                ref images,
                has_sync_semaphore: true
            } if images.len() == 2
        ));
        assert_eq!(sc_fds.len(), 3);

        let (tx, rx) = oneshot::channel();
        rt_handle.block_on(async {
            ctrl_for_client
                .send(RuntimeControlCommand::QueryHeldOpenXrFds(tx))
                .await
                .unwrap();
        });
        assert_eq!(rt_handle.block_on(rx).unwrap(), 3);

        // 非法顺序报错校验
        assert!(matches!(
            client.call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            ),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));
        assert!(matches!(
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
        ));
        assert!(matches!(
            client.call(&BeginFrameRequest { session_id: sid }, &[]),
            Err(RenderClientError::Server(
                RenderRpcError::ProtocolViolation { .. }
            ))
        ));

        // 正常四态流转：Acquire -> Wait -> Release -> WaitFrame -> BeginFrame -> EndFrame -> complete_consume
        let (acq0, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(acq0.slot_index, 0);

        assert!(matches!(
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
        ));

        let (wait0, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            )
            .unwrap();
        assert_eq!(wait0.slot_index, 0);

        assert!(matches!(
            client.call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            ),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));

        let (rel0, _) = client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(rel0.released_slot_index, 0);

        let (acq1, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(acq1.slot_index, 1);

        let (wf, _) = client
            .call(&WaitFrameRequest { session_id: sid }, &[])
            .unwrap();
        assert!(wf.should_render);
        let _ = client
            .call(&BeginFrameRequest { session_id: sid }, &[])
            .unwrap();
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
                    sync: FrameSyncDesc::default(),
                },
                &[],
            )
            .unwrap();
        assert_eq!(ef.in_flight_slots, vec![(sc_id, 0)]);

        // Slot 0 已 Release 并进入 InFlightConsumer，Slot 1 处于 AcquiredByApp：
        // 按 OpenXR 1.0 Section 10.7，再次 Acquire 可预约在途的 Slot 0，但连续持满全部 2 槽后再 Acquire 必须报 InvalidSlotTransition
        let (acq_inflight, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(acq_inflight.slot_index, 0);

        assert!(matches!(
            client.call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            ),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));

        // 先完成队首 Slot 1 的 Wait + Release，使预约的 Slot 0 成为队首；消费完成前 timeout=0 必须返回 timed_out=true
        let (wait1, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            )
            .unwrap();
        assert_eq!(wait1.slot_index, 1);
        assert!(!wait1.timed_out);
        let (rel1, _) = client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(rel1.released_slot_index, 1);

        let (wait_pending, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 15_000_000,
                },
                &[],
            )
            .unwrap();
        assert_eq!(wait_pending.slot_index, 0);
        assert!(
            wait_pending.timed_out,
            "CompleteOpenXrConsume 前 WaitSwapchainImage 超时应返回 timed_out=true"
        );

        let (tx, rx) = oneshot::channel();
        rt_handle.block_on(async {
            ctrl_for_client
                .send(RuntimeControlCommand::CompleteOpenXrConsume {
                    session_id: sid,
                    swapchain_id: sc_id,
                    slot_index: 0,
                    reply: tx,
                })
                .await
                .unwrap();
        });
        rt_handle.block_on(rx).unwrap().unwrap();

        let (wait_ready, _) = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                    timeout_ns: 1_000_000,
                },
                &[],
            )
            .unwrap();
        assert_eq!(wait_ready.slot_index, 0);
        assert!(!wait_ready.timed_out);

        // 双目独立 Swapchain 原子校验回归：左眼已 Release 进入 ReleasedReady 而右眼尚未 Release 时，
        // EndFrame 必须在修改任何槽位状态前报错，绝不能将左眼提前锁进 InFlightConsumer 导致泄漏
        let (rel_left, _) = client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        assert_eq!(rel_left.released_slot_index, 0);

        let (sc_right_resp, _sc_right_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sid,
                    width: 512,
                    height: 512,
                    format: 43,
                    array_size: 1,
                    sample_count: 1,
                    usage_flags: 1,
                },
                &[],
            )
            .unwrap();
        let sc_right = sc_right_resp.swapchain_id;

        let (wf2, _) = client
            .call(&WaitFrameRequest { session_id: sid }, &[])
            .unwrap();
        let _ = client
            .call(&BeginFrameRequest { session_id: sid }, &[])
            .unwrap();
        let make_dual_end_frame = || EndFrameRequest {
            session_id: sid,
            display_time: wf2.predicted_display_time,
            layers: vec![ProjectionLayerDesc {
                views: vec![
                    ProjectionViewDesc {
                        sub_image: SwapchainSubImageRect {
                            swapchain_id: sc_id,
                            array_index: 0,
                            x: 0,
                            y: 0,
                            width: 512,
                            height: 512,
                        },
                        orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                        position_xyz: [-0.032, 0.0, 0.0],
                        fov_radians: [-0.8, 0.8, 0.8, -0.8],
                    },
                    ProjectionViewDesc {
                        sub_image: SwapchainSubImageRect {
                            swapchain_id: sc_right,
                            array_index: 0,
                            x: 0,
                            y: 0,
                            width: 512,
                            height: 512,
                        },
                        orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
                        position_xyz: [0.032, 0.0, 0.0],
                        fov_radians: [-0.8, 0.8, 0.8, -0.8],
                    },
                ],
                render_head_pose: None,
            }],
            sync: FrameSyncDesc::default(),
        };
        assert!(matches!(
            client.call(&make_dual_end_frame(), &[]),
            Err(RenderClientError::Server(
                RenderRpcError::InvalidSlotTransition { .. }
            ))
        ));

        // 补齐右眼 Acquire + Wait + Release 后在同一帧内重试 EndFrame 必须成功，证明左眼 ReleasedReady 未被破坏
        let (acq_r, _) = client
            .call(
                &AcquireSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_right,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(
                &WaitSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_right,
                    timeout_ns: 1_000_000,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(
                &ReleaseSwapchainImageRequest {
                    session_id: sid,
                    swapchain_id: sc_right,
                },
                &[],
            )
            .unwrap();
        let (ef2, _) = client.call(&make_dual_end_frame(), &[]).unwrap();
        assert_eq!(
            ef2.in_flight_slots,
            vec![(sc_id, 0), (sc_right, acq_r.slot_index)]
        );

        let _ = client
            .call(
                &DestroySwapchainRequest {
                    session_id: sid,
                    swapchain_id: sc_right,
                },
                &[],
            )
            .unwrap();

        let _ = client
            .call(
                &DestroySwapchainRequest {
                    session_id: sid,
                    swapchain_id: sc_id,
                },
                &[],
            )
            .unwrap();
        let _ = client
            .call(&DestroySessionRequest { session_id: sid }, &[])
            .unwrap();

        // 模拟异常客户端断连不调 Destroy -> 服务端必须级联回收全部 FD
        let (sess2, _) = client
            .call(
                &CreateSessionRequest {
                    vulkan_device_uuid: [0x99; 16],
                },
                &[],
            )
            .unwrap();
        let (_sc2, _sc2_fds) = client
            .call(
                &CreateSwapchainRequest {
                    session_id: sess2.session_id,
                    width: 256,
                    height: 256,
                    format: 43,
                    array_size: 1,
                    sample_count: 1,
                    usage_flags: 1,
                },
                &[],
            )
            .unwrap();
        drop(sc_fds);
        drop(hs_fds);
        drop(client);
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (tx, rx) = oneshot::channel();
            agent
                .control_tx
                .send(RuntimeControlCommand::QueryHeldOpenXrFds(tx))
                .await
                .unwrap();
            let held = rx.await.unwrap();
            if held == 0 && agent.state_rx.borrow().openxr_active_sessions == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("客户端断连后服务端必须释放全部 Swapchain FD 与会话");

    let leaked_swapchain_fds = count_fds_matching("pico-swapchain-");
    assert_eq!(
        leaked_swapchain_fds, 0,
        "检测到 OpenXR SCM_RIGHTS Swapchain FD 泄漏: leaked={leaked_swapchain_fds}"
    );

    agent.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_openxr_socket_lock_protects_active_instance_from_secondary_agent() {
    use pico_ipc::render::{RenderHandshakeRequest, RenderIpcClient};
    use std::os::unix::net::UnixStream as StdUnixStream;

    let tmp = tempfile::tempdir().unwrap();
    let run1_dir = tmp.path().join("run1");
    let run2_dir = tmp.path().join("run2");
    let shared_state_paths = RuntimePaths::from_dir(tmp.path().join("shared-state/pico-rs"));

    let mut cfg1 = test_runtime_config(&tmp);
    cfg1.runtime_paths = RuntimePaths::from_dir(run1_dir);
    cfg1.openxr_state_paths = Some(shared_state_paths.clone());
    cfg1.config_file_path = Some(tmp.path().join("cfg1.json"));
    cfg1.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg1.shm_name = format!("pico-state-lock-1-{}", std::process::id());
    let agent1 = start_agent_runtime(cfg1).await.unwrap();
    assert_eq!(
        agent1.openxr_state_socket.as_deref(),
        Some(shared_state_paths.openxr_socket().as_path())
    );
    assert!(shared_state_paths.openxr_socket().exists());

    // 启动指向同一 state 目录的第二个隔离实例：因 openxr_state.lock 已被 agent1 持有，
    // agent2 必须降级仅监听主 socket，绝不能 unlink/覆盖 agent1 的 state openxr.sock
    let mut cfg2 = test_runtime_config(&tmp);
    cfg2.runtime_paths = RuntimePaths::from_dir(run2_dir);
    cfg2.openxr_state_paths = Some(shared_state_paths.clone());
    cfg2.config_file_path = Some(tmp.path().join("cfg2.json"));
    cfg2.host_capabilities_override = Some(pico_ipc::control::HostCapabilities::default());
    cfg2.shm_name = format!("pico-state-lock-2-{}", std::process::id());
    let agent2 = start_agent_runtime(cfg2).await.unwrap();
    assert_eq!(
        agent2.openxr_state_socket, None,
        "已有活跃实例持有 openxr_state.lock 时，次级实例不得抢占 state openxr.sock"
    );

    // agent2 停服后，agent1 的 state openxr.sock 必须完好无损并仍可正常完成 OpenXR 握手
    agent2.shutdown().await;
    assert!(
        shared_state_paths.openxr_socket().exists(),
        "次级实例退出绝不能删除活跃主实例正在监听的 state openxr.sock"
    );
    let state_sock_path = shared_state_paths.openxr_socket();
    let hs_ok = tokio::task::spawn_blocking(move || {
        let stream =
            StdUnixStream::connect(&state_sock_path).expect("state openxr.sock 必须仍可达");
        let mut client = RenderIpcClient::new(stream);
        let (ok, fds) = client
            .call(
                &RenderHandshakeRequest {
                    client_version: IpcVersion::CURRENT,
                    application_name: "state-lock-guard-test".to_owned(),
                    attach_client_token: None,
                },
                &[],
            )
            .expect("活跃实例 state openxr.sock 握手必须成功");
        assert_eq!(fds.len(), 1);
        ok.runtime_name
    })
    .await
    .unwrap();
    assert!(!hs_ok.is_empty());

    // agent1 停服后释放锁并清理 state openxr.sock
    agent1.shutdown().await;
    assert!(!shared_state_paths.openxr_socket().exists());
}
