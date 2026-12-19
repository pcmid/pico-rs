use std::sync::Arc;

use pico_ipc::shm::TrackingShmWriter;

use super::super::*;

#[tokio::test(flavor = "current_thread")]
async fn openxr_registry_pooled_client_token_concurrent_wait_wake_and_end_session_reset() {
    use pico_ipc::render::{
        AcquireSwapchainImageRequest, BeginFrameRequest, CreateSessionRequest,
        CreateSwapchainRequest, EndFrameRequest, EndSessionRequest, FrameSyncDesc,
        ProjectionLayerDesc, ProjectionViewDesc, ReleaseSwapchainImageRequest, RenderHandshakeOk,
        RenderHandshakeRequest, RenderOkEnvelope, RenderRequestEnvelope, SwapchainSubImageRect,
        WaitFrameRequest, WaitSwapchainImageRequest,
    };
    use pico_ipc::version::IpcVersion;
    use tokio::sync::oneshot;

    use crate::openxr_ipc::{FrameConsumeMode, RenderServerEvent, SwapchainAllocMode};

    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-oxr-pool-reg-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _state_rx) = DaemonCore::new(Arc::clone(&shm_writer));
    core.swapchain_alloc_mode = SwapchainAllocMode::MetadataOnly { slot_count: 1 };
    core.frame_consume_mode = FrameConsumeMode::Deferred;

    // 1) 主连接 (client_id=10) 握手拿 `client_token`，池附加连接 (client_id=11) 携带该 token 共享同一逻辑客户端。
    let (resp10, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "pool-test".to_owned(),
            attach_client_token: None,
        }),
        Vec::new(),
    );
    let token = match resp10.expect("primary handshake") {
        RenderOkEnvelope::Handshake(RenderHandshakeOk {
            client_token: Some(t),
            ..
        }) => t,
        other => panic!("expected Handshake with client_token, got {other:?}"),
    };

    let (resp11, _) = core.process_render_request(
        11,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "pool-test".to_owned(),
            attach_client_token: Some(token),
        }),
        Vec::new(),
    );
    assert!(matches!(resp11, Ok(RenderOkEnvelope::Handshake(_))));

    // 2) 在主连接上创建会话与 1 槽 Swapchain，随后在附加连接 11 上直接操作同一 session/swapchain。
    let (cs_resp, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [0u8; 16],
        }),
        Vec::new(),
    );
    let session_id = match cs_resp.unwrap() {
        RenderOkEnvelope::CreateSession(ok) => ok.session_id,
        other => panic!("unexpected {other:?}"),
    };
    let (sc_resp, _) = core.process_render_request(
        11,
        RenderRequestEnvelope::CreateSwapchain(CreateSwapchainRequest {
            session_id,
            width: 64,
            height: 64,
            format: 37,
            array_size: 2,
            sample_count: 1,
            usage_flags: 1,
        }),
        Vec::new(),
    );
    let swapchain_id = match sc_resp.unwrap() {
        RenderOkEnvelope::CreateSwapchain(ok) => ok.swapchain_id,
        other => panic!("unexpected {other:?}"),
    };

    // 第 1 帧使唯一槽位进入 InFlightConsumer，随后再次 Acquire 并在连接 11 上挂起 WaitSwapchainImage。
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::WaitFrame(WaitFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::BeginFrame(BeginFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            11,
            RenderRequestEnvelope::AcquireSwapchainImage(AcquireSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            11,
            RenderRequestEnvelope::WaitSwapchainImage(WaitSwapchainImageRequest {
                session_id,
                swapchain_id,
                timeout_ns: i64::MAX,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let _ = core
        .process_render_request(
            11,
            RenderRequestEnvelope::ReleaseSwapchainImage(ReleaseSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let layer = ProjectionLayerDesc {
        views: vec![ProjectionViewDesc {
            sub_image: SwapchainSubImageRect {
                swapchain_id,
                array_index: 0,
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
            position_xyz: [0.0, 0.0, 0.0],
            fov_radians: [-0.5, 0.5, 0.5, -0.5],
        }],
        render_head_pose: None,
    };
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::EndFrame(EndFrameRequest {
                session_id,
                display_time: pico_ipc::time::MonotonicNs::from_raw_ns(10_000_000),
                layers: vec![layer.clone()],
                sync: FrameSyncDesc::default(),
            }),
            Vec::new(),
        )
        .0
        .unwrap();

    // 再次 Acquire 槽位 0 并在连接 11 上挂起 WaitSwapchainImage；连接 10 仍可无阻塞并发执行 WaitFrame。
    let _ = core
        .process_render_request(
            11,
            RenderRequestEnvelope::AcquireSwapchainImage(AcquireSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let (wait_tx1, mut wait_rx1) = oneshot::channel();
    core.handle_render_event(RenderServerEvent::Request {
        client_id: 11,
        request: RenderRequestEnvelope::WaitSwapchainImage(WaitSwapchainImageRequest {
            session_id,
            swapchain_id,
            timeout_ns: i64::MAX,
        }),
        received_fds: Vec::new(),
        reply: wait_tx1,
    });
    assert!(
        wait_rx1.try_recv().is_err(),
        "slot 0 is InFlight so wait must park"
    );

    // 并发连接 10 执行 WaitFrame 立即成功返回！
    let (wf_concurrent, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::WaitFrame(WaitFrameRequest { session_id }),
        Vec::new(),
    );
    assert!(matches!(wf_concurrent, Ok(RenderOkEnvelope::WaitFrame(_))));

    // 下游完成消费归还槽位 -> 挂起的连接 11 立即被唤醒就绪。
    core.openxr_registry
        .complete_consume(session_id, swapchain_id, 0)
        .unwrap();
    let (woken1, _) = wait_rx1.await.expect("wait_rx1 woken");
    assert!(matches!(
        woken1,
        Ok(RenderOkEnvelope::WaitSwapchainImage(ok)) if !ok.timed_out && ok.slot_index == 0
    ));

    // 3) 断开附加连接 11：主连接 10 仍存活，会话绝不被误销毁。
    core.handle_render_event(RenderServerEvent::ClientDisconnected { client_id: 11 });
    assert_eq!(core.openxr_registry.active_session_count(), 1);

    // 4) 调用 `EndSession`：所有未释放/在途 Swapchain 槽位及会话帧状态同步复位，后续新周期立即可用。
    let (es_resp, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::EndSession(EndSessionRequest { session_id }),
        Vec::new(),
    );
    assert!(matches!(es_resp, Ok(RenderOkEnvelope::EndSession(_))));

    // 复位后无需释放旧帧即可重新 WaitFrame -> BeginFrame -> Acquire -> WaitSwapchainImage 立即就绪。
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::WaitFrame(WaitFrameRequest { session_id }),
            Vec::new(),
        )
        .0
        .unwrap();
    let (bf_after, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::BeginFrame(BeginFrameRequest { session_id }),
        Vec::new(),
    );
    assert!(matches!(
        bf_after,
        Ok(RenderOkEnvelope::BeginFrame(ok)) if !ok.frame_discarded
    ));
    let _ = core
        .process_render_request(
            10,
            RenderRequestEnvelope::AcquireSwapchainImage(AcquireSwapchainImageRequest {
                session_id,
                swapchain_id,
            }),
            Vec::new(),
        )
        .0
        .unwrap();
    let (wait_after, _) = core.process_render_request(
        10,
        RenderRequestEnvelope::WaitSwapchainImage(WaitSwapchainImageRequest {
            session_id,
            swapchain_id,
            timeout_ns: 0,
        }),
        Vec::new(),
    );
    assert!(matches!(
        wait_after,
        Ok(RenderOkEnvelope::WaitSwapchainImage(ok)) if !ok.timed_out && ok.slot_index == 0
    ));

    // 最后一条连接 10 断开后会话自动清理归零。
    core.handle_render_event(RenderServerEvent::ClientDisconnected { client_id: 10 });
    assert_eq!(core.openxr_registry.active_session_count(), 0);
}

#[test]
fn duplicate_render_handshake_on_same_raw_socket_is_rejected_with_protocol_violation() {
    use pico_ipc::render::{
        CreateSessionRequest, RenderHandshakeRequest, RenderOkEnvelope, RenderRequestEnvelope,
        RenderRpcError,
    };
    use pico_ipc::version::IpcVersion;

    let shm_writer = Arc::new(
        TrackingShmWriter::create(&format!("pico-oxr-dup-hs-test-{}", std::process::id()))
            .expect("create test tracking shm"),
    );
    let (mut core, _rx) = DaemonCore::new(shm_writer);

    let (hs1, fds1) = core.process_render_request(
        21,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "dup-handshake-test".to_owned(),
            attach_client_token: None,
        }),
        Vec::new(),
    );
    assert_eq!(fds1.len(), 1);
    let token = match hs1.expect("primary handshake must succeed") {
        RenderOkEnvelope::Handshake(ok) => ok.client_token.expect("token issued"),
        other => panic!("unexpected ok: {other:?}"),
    };

    // 同一主连接 21 再次发送主握手或附加握手均必须拒绝，且不得泄漏新 token / SHM FD 或破坏既有注册
    for dup_token in [None, Some(token)] {
        let (dup_res, dup_fds) = core.process_render_request(
            21,
            RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "dup-handshake-test".to_owned(),
                attach_client_token: dup_token,
            }),
            Vec::new(),
        );
        assert!(dup_fds.is_empty());
        assert!(matches!(
            dup_res,
            Err(RenderRpcError::ProtocolViolation { .. })
        ));
    }

    // 正常附加的新物理连接 22 成功附加后，若在 22 上再次握手同样被拒绝且不篡改逻辑归属
    let (hs2, fds2) = core.process_render_request(
        22,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "dup-handshake-test".to_owned(),
            attach_client_token: Some(token),
        }),
        Vec::new(),
    );
    assert!(fds2.is_empty());
    assert!(matches!(hs2, Ok(RenderOkEnvelope::Handshake(_))));
    assert_eq!(core.openxr_registry.resolve_logical_client_id(22), 21);

    let (dup_attached, _) = core.process_render_request(
        22,
        RenderRequestEnvelope::Handshake(RenderHandshakeRequest {
            client_version: IpcVersion::CURRENT,
            application_name: "dup-handshake-test".to_owned(),
            attach_client_token: None,
        }),
        Vec::new(),
    );
    assert!(matches!(
        dup_attached,
        Err(RenderRpcError::ProtocolViolation { .. })
    ));
    assert_eq!(core.openxr_registry.resolve_logical_client_id(22), 21);

    // 原主连接会话创建仍然正常有效
    let (cs, _) = core.process_render_request(
        21,
        RenderRequestEnvelope::CreateSession(CreateSessionRequest {
            vulkan_device_uuid: [3u8; 16],
        }),
        Vec::new(),
    );
    assert!(matches!(cs, Ok(RenderOkEnvelope::CreateSession(_))));
}
