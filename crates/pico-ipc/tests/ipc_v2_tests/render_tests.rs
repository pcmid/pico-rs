use std::os::unix::io::AsFd;
use std::os::unix::net::UnixStream;

use pico_ipc::IpcError;
use pico_ipc::render::{
    CreateSessionOk, CreateSessionRequest, ImportedGpuImageDesc, RenderClientError,
    RenderHandshakeOk, RenderHandshakeRequest, RenderIpcClient, RenderOkEnvelope,
    RenderRequestEnvelope, RenderRpcError, SwapchainBacking, SwapchainSlotState,
    SwapchainSlotTracker, recv_render_request, send_render_response,
};
use pico_ipc::shm::{TrackingShmReader, TrackingShmWriter};
use pico_ipc::version::IpcVersion;

#[test]
fn render_rpc_never_swallows_server_errors_and_passes_shm_fd() {
    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    let writer = TrackingShmWriter::create("render-handshake-shm").unwrap();
    let ro_shm = writer.export_readonly_fd().unwrap();

    let server_thread = std::thread::spawn(move || {
        // 1) Handshake -> Ok + read-only SHM FD
        let (req1, fds1) = recv_render_request(&server_sock).unwrap();
        assert!(fds1.is_empty());
        assert!(matches!(req1, RenderRequestEnvelope::Handshake(_)));
        let ok_hs = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
            negotiated_version: IpcVersion::CURRENT,
            runtime_name: "pico-rs".to_owned(),
            client_token: None,
            recommended_eye_width: 0,
            recommended_eye_height: 0,
        }));
        send_render_response(&server_sock, &ok_hs, &[ro_shm.as_fd()]).unwrap();

        // 2) CreateSession -> Ok
        let (req2, _) = recv_render_request(&server_sock).unwrap();
        assert!(matches!(req2, RenderRequestEnvelope::CreateSession(_)));
        send_render_response(
            &server_sock,
            &Ok(RenderOkEnvelope::CreateSession(CreateSessionOk {
                session_id: 77,
            })),
            &[],
        )
        .unwrap();

        // 3) CreateSession -> Server Business Error
        let (_req3, _) = recv_render_request(&server_sock).unwrap();
        send_render_response(
            &server_sock,
            &Err(RenderRpcError::ProtocolViolation {
                detail: "GPU UUID 不匹配".to_owned(),
            }),
            &[],
        )
        .unwrap();
    });

    let mut client = RenderIpcClient::new(client_sock);
    let (hs_ok, hs_fds) = client
        .call(
            &RenderHandshakeRequest {
                client_version: IpcVersion::CURRENT,
                application_name: "vr-test".to_owned(),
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
                vulkan_device_uuid: [0xAB; 16],
            },
            &[],
        )
        .unwrap();
    assert_eq!(sess_ok.session_id, 77);

    let err = client
        .call(
            &CreateSessionRequest {
                vulkan_device_uuid: [0x00; 16],
            },
            &[],
        )
        .unwrap_err();
    assert!(matches!(
        err,
        RenderClientError::Server(RenderRpcError::ProtocolViolation { .. })
    ));

    server_thread.join().unwrap();
}

#[test]
fn four_state_swapchain_slot_machine_unified_for_metadata_and_imported_gpu() {
    let backings = [
        SwapchainBacking::MetadataOnly { slot_count: 2 },
        SwapchainBacking::ImportedGpuImages {
            images: vec![
                ImportedGpuImageDesc {
                    width: 2160,
                    height: 2160,
                    format: 43,
                    memory_size: 16 * 1024 * 1024,
                    row_pitch: 2160 * 4,
                    drm_format_modifier: Some(0),
                };
                2
            ],
            has_sync_semaphore: true,
        },
    ];

    for backing in &backings {
        let mut tracker = SwapchainSlotTracker::from_backing(backing).unwrap();
        assert_eq!(tracker.slot_state(0), Some(SwapchainSlotState::Free));
        assert_eq!(tracker.slot_state(1), Some(SwapchainSlotState::Free));

        // Free -> AcquiredByApp
        let s0 = tracker.acquire().unwrap();
        assert_eq!(s0, 0);
        // Releasing BEFORE wait_acquired() must fail per OpenXR 1.0 Section 10.7
        assert!(matches!(
            tracker.release(),
            Err(RenderRpcError::InvalidSlotTransition { .. })
        ));
        assert_eq!(tracker.wait_acquired().unwrap(), 0);
        // Duplicate wait_acquired() before release() must also fail
        assert!(matches!(
            tracker.wait_acquired(),
            Err(RenderRpcError::InvalidSlotTransition { .. })
        ));
        assert_eq!(
            tracker.slot_state(0),
            Some(SwapchainSlotState::AcquiredByApp)
        );

        // AcquiredByApp -> ReleasedReady (MUST NOT prematurely return to Free!)
        let released = tracker.release().unwrap();
        assert_eq!(released, 0);
        assert_eq!(
            tracker.slot_state(0),
            Some(SwapchainSlotState::ReleasedReady),
            "ReleaseSwapchainImage 只能推进到 ReleasedReady，绝不能提前回到 Free"
        );

        // While slot 0 is ReleasedReady, acquiring again must hand out slot 1, not overwrite slot 0
        let s1 = tracker.acquire().unwrap();
        assert_eq!(s1, 1);

        // EndFrame transitions slot 0 from ReleasedReady -> InFlightConsumer
        let inflight = tracker.lock_for_end_frame().unwrap();
        assert_eq!(inflight, 0);
        assert_eq!(
            tracker.slot_state(0),
            Some(SwapchainSlotState::InFlightConsumer)
        );

        // Per OpenXR 1.0 Section 10.7: slot 0 was released to compositor (InFlightConsumer),
        // so acquiring next slot reserves slot 0 index while keeping it InFlightConsumer;
        // acquiring a third time when all 2 slots are held by app must fail with InvalidSlotTransition.
        assert_eq!(tracker.acquire().unwrap(), 0);
        assert_eq!(
            tracker.slot_state(0),
            Some(SwapchainSlotState::InFlightConsumer)
        );
        assert!(matches!(
            tracker.acquire(),
            Err(RenderRpcError::InvalidSlotTransition { .. })
        ));

        // Finish slot 1 (front of acquired_fifo) first: wait -> release -> EndFrame
        assert!(matches!(
            tracker.release(),
            Err(RenderRpcError::InvalidSlotTransition { .. })
        ));
        assert_eq!(tracker.wait_acquired().unwrap(), 1);
        assert!(matches!(
            tracker.wait_acquired(),
            Err(RenderRpcError::InvalidSlotTransition { .. })
        ));
        assert_eq!(tracker.release().unwrap(), 1);
        assert_eq!(tracker.lock_for_end_frame().unwrap(), 1);

        // Now reserved slot 0 is at front of acquired_fifo, still InFlightConsumer -> not yet writable
        assert_eq!(
            tracker.try_wait_acquired().unwrap(),
            pico_ipc::render::WaitSlotStatus::PendingConsumer(0)
        );
        assert!(matches!(
            tracker.release(),
            Err(RenderRpcError::InvalidSlotTransition { .. })
        ));

        // Consumer completion hands reserved slot 0 directly to AcquiredByApp; slot 1 returns to Free
        tracker.complete_consume(0).unwrap();
        assert_eq!(
            tracker.slot_state(0),
            Some(SwapchainSlotState::AcquiredByApp)
        );
        assert_eq!(tracker.wait_acquired().unwrap(), 0);
        assert_eq!(tracker.release().unwrap(), 0);
        assert_eq!(tracker.lock_for_end_frame().unwrap(), 0);
        tracker.complete_consume(1).unwrap();
        tracker.complete_consume(0).unwrap();
        assert_eq!(tracker.slot_state(0), Some(SwapchainSlotState::Free));
        assert_eq!(tracker.slot_state(1), Some(SwapchainSlotState::Free));
    }
}

#[test]
fn swapchain_tracker_reclaims_unsubmitted_released_slot_after_discarded_frame() {
    let mut tracker = SwapchainSlotTracker::new(1).unwrap();
    assert_eq!(tracker.acquire().unwrap(), 0);
    assert_eq!(tracker.wait_acquired().unwrap(), 0);
    assert_eq!(tracker.release().unwrap(), 0);
    assert_eq!(
        tracker.slot_state(0),
        Some(SwapchainSlotState::ReleasedReady)
    );

    // 若上一帧被丢弃未调用 EndFrame，下一帧重新 Acquire 不应卡死在单槽位
    assert_eq!(tracker.acquire().unwrap(), 0);
    assert_eq!(
        tracker.slot_state(0),
        Some(SwapchainSlotState::AcquiredByApp)
    );
    assert_eq!(tracker.wait_acquired().unwrap(), 0);
    assert_eq!(tracker.release().unwrap(), 0);
    assert_eq!(tracker.lock_for_end_frame().unwrap(), 0);
    assert_eq!(
        tracker.slot_state(0),
        Some(SwapchainSlotState::InFlightConsumer)
    );
    // 已被消费锁定的 InFlightConsumer 槽位绝不能被提前抢占为可写：
    // acquire 仅预约其索引并保持 InFlightConsumer 状态，消费完成前 wait_acquired 必须拒绝，重复 acquire 必须报错
    assert_eq!(tracker.acquire().unwrap(), 0);
    assert_eq!(
        tracker.slot_state(0),
        Some(SwapchainSlotState::InFlightConsumer)
    );
    assert!(tracker.acquire().is_err());
    assert!(tracker.wait_acquired().is_err());
    tracker.complete_consume(0).unwrap();
    assert_eq!(
        tracker.slot_state(0),
        Some(SwapchainSlotState::AcquiredByApp)
    );
    assert_eq!(tracker.wait_acquired().unwrap(), 0);
    assert_eq!(tracker.release().unwrap(), 0);
}

#[test]
fn render_ipc_client_shuts_down_stream_on_timeout_or_variant_mismatch_but_keeps_rpc_errors_reusable()
 {
    use pico_ipc::render::{
        DestroySessionOk, DestroySessionRequest, ReleaseSwapchainImageRequest, WaitFrameOk,
        WaitFrameRequest, WaitSwapchainImageOk, WaitSwapchainImageRequest,
    };
    use pico_ipc::time::MonotonicNs;
    use std::time::Duration;

    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    client_sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let server_thread = std::thread::spawn(move || {
        // 1) 服务端返回结构完整的业务错误 RenderRpcError：连接必须保持帧同步可复用
        let (req1, _) = recv_render_request(&server_sock).unwrap();
        assert!(matches!(
            req1,
            RenderRequestEnvelope::ReleaseSwapchainImage(_)
        ));
        send_render_response(
            &server_sock,
            &Err(RenderRpcError::InvalidSlotTransition {
                detail: "not acquired".to_owned(),
            }),
            &[],
        )
        .unwrap();

        // 2) 后续正常请求仍可正常收发
        let (req2, _) = recv_render_request(&server_sock).unwrap();
        assert!(matches!(req2, RenderRequestEnvelope::WaitFrame(_)));
        send_render_response(
            &server_sock,
            &Ok(RenderOkEnvelope::WaitFrame(WaitFrameOk {
                predicted_display_time: MonotonicNs::from_raw_ns(123_456),
                predicted_display_period_ns: 11_111_111,
                should_render: true,
            })),
            &[],
        )
        .unwrap();

        // 3) 模拟读超时后服务端才尝试补发迟到响应：客户端在超时返回前已 shutdown(Both)，
        //    服务端写出或下一轮读取立即感知断连退出，绝不会残留串包响应
        let (req3, _) = recv_render_request(&server_sock).unwrap();
        assert!(matches!(req3, RenderRequestEnvelope::WaitSwapchainImage(_)));
        std::thread::sleep(Duration::from_millis(90));
        let _ = send_render_response(
            &server_sock,
            &Ok(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                slot_index: 0,
                timed_out: false,
            })),
            &[],
        );
        assert!(
            matches!(
                recv_render_request(&server_sock),
                Err(IpcError::UnexpectedEof | IpcError::Io(_))
            ),
            "server must immediately observe client shutdown instead of staying parked"
        );
    });

    let mut client = RenderIpcClient::new(client_sock);
    let err1 = client
        .call(
            &ReleaseSwapchainImageRequest {
                session_id: 1,
                swapchain_id: 1,
            },
            &[],
        )
        .unwrap_err();
    assert!(matches!(
        err1,
        RenderClientError::Server(RenderRpcError::InvalidSlotTransition { .. })
    ));

    let (wf, _) = client
        .call(&WaitFrameRequest { session_id: 1 }, &[])
        .expect("stream must remain reusable after structured RenderRpcError");
    assert_eq!(wf.predicted_display_time.as_ns(), 123_456);

    let timeout_err = client
        .call_with_read_timeout(
            &WaitSwapchainImageRequest {
                session_id: 1,
                swapchain_id: 1,
                timeout_ns: 1_000_000_000,
            },
            &[],
            Some(Duration::from_millis(25)),
        )
        .unwrap_err();
    assert!(matches!(
        timeout_err,
        RenderClientError::Transport(IpcError::Io(_))
    ));

    // 即使稍等片刻让服务端走到迟到发送点，客户端后续不同类型 RPC 也必须立即报 Transport 断连，
    // 绝不读到迟到的 WaitSwapchainImageOk 触发 UnexpectedResponseVariant 串包
    std::thread::sleep(Duration::from_millis(100));
    let post_shutdown_err = client
        .call(&DestroySessionRequest { session_id: 1 }, &[])
        .unwrap_err();
    assert!(
        matches!(post_shutdown_err, RenderClientError::Transport(_)),
        "expected Transport error on shut-down stream, got {post_shutdown_err:?}"
    );
    server_thread.join().unwrap();

    // 4) UnexpectedResponseVariant 同样必须主动 shutdown 流，通知服务端读循环退出
    let (client_sock2, server_sock2) = UnixStream::pair().unwrap();
    let server_thread2 = std::thread::spawn(move || {
        let (_req, _) = recv_render_request(&server_sock2).unwrap();
        send_render_response(
            &server_sock2,
            &Ok(RenderOkEnvelope::DestroySession(DestroySessionOk)),
            &[],
        )
        .unwrap();
        assert!(matches!(
            recv_render_request(&server_sock2),
            Err(IpcError::UnexpectedEof | IpcError::Io(_))
        ));
    });
    let mut client2 = RenderIpcClient::new(client_sock2);
    let variant_err = client2
        .call(&WaitFrameRequest { session_id: 1 }, &[])
        .unwrap_err();
    assert!(matches!(
        variant_err,
        RenderClientError::UnexpectedResponseVariant {
            expected: "WaitFrame",
            actual: "DestroySession",
        }
    ));
    assert!(matches!(
        client2.call(&WaitFrameRequest { session_id: 1 }, &[]),
        Err(RenderClientError::Transport(_))
    ));
    server_thread2.join().unwrap();
}
