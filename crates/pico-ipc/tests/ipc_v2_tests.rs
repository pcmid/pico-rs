use std::fs;
use std::mem::size_of;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsFd, AsRawFd};
use std::ptr;

use pico_ipc::IpcError;
use pico_ipc::runtime_dir::{RuntimePaths, SingleInstanceLock};
use pico_ipc::shm::{
    BatteryTelemetryUpdate, MotionPoseState, PoseFrameData, Posef, Quatf, TrackingShmLayoutV2,
    TrackingShmReader, TrackingShmWriter, Vec3f,
};
use pico_ipc::time::{MonotonicNs, WallUnixMs, WallUnixUs};
use pico_ipc::version::{IpcVersion, negotiate_version};

#[test]
fn runtime_dir_0700_symlink_rejection_flock_and_v2_version_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("pico-rs");
    let paths = RuntimePaths::from_dir(base.clone());
    paths.ensure_secure_dir().unwrap();

    let mode = fs::metadata(&base).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);

    // Reject symlink directory
    let symlink_target = tmp.path().join("real_dir");
    fs::create_dir(&symlink_target).unwrap();
    let symlink_path = tmp.path().join("link_dir");
    std::os::unix::fs::symlink(&symlink_target, &symlink_path).unwrap();
    let bad_paths = RuntimePaths::from_dir(symlink_path);
    assert!(matches!(
        bad_paths.ensure_secure_dir(),
        Err(IpcError::UnsafeRuntimeDir { .. })
    ));

    // Non-blocking SingleInstanceLock
    let lock1 = SingleInstanceLock::acquire(&paths.agent_lock()).unwrap();
    assert!(matches!(
        SingleInstanceLock::acquire(&paths.agent_lock()),
        Err(IpcError::AlreadyLocked { .. })
    ));
    drop(lock1);
    let _lock2 = SingleInstanceLock::acquire(&paths.agent_lock()).unwrap();

    // Version v2.0 negotiation: downward minor negotiation + rejects v1.x and v3.x
    assert_eq!(
        negotiate_version(IpcVersion::new(2, 0)).unwrap(),
        IpcVersion::new(2, 0)
    );
    assert_eq!(
        negotiate_version(IpcVersion::new(2, 3)).unwrap(),
        IpcVersion::new(2, 0)
    );
    assert_eq!(
        negotiate_version(IpcVersion::new(2, u16::MAX)).unwrap(),
        IpcVersion::new(2, 0)
    );
    assert!(matches!(
        negotiate_version(IpcVersion::new(1, 0)),
        Err(IpcError::VersionMismatch { .. })
    ));
    assert!(matches!(
        negotiate_version(IpcVersion::new(3, 0)),
        Err(IpcError::VersionMismatch { .. })
    ));

    // Strongly-typed clocks sanity check
    let t0 = MonotonicNs::now();
    let t1 = MonotonicNs::now();
    assert!(t1 >= t0);
    assert_eq!(MonotonicNs::from_raw_ns(12_345_678).as_us(), 12_345);
    assert_eq!(MonotonicNs::from_raw_ns(-5_000).as_us(), -5);
    assert_eq!(MonotonicNs::from_raw_ns(-5_000).as_non_negative_us(), 0);
    assert_eq!(
        MonotonicNs::from_raw_ns(12_345_678).as_non_negative_us(),
        12_345
    );
    assert!(MonotonicNs::now_us() >= 0);
    assert!(WallUnixUs::now().as_us() > 0);
    assert!(WallUnixMs::now().as_ms() > 0);
}

#[test]
fn picotrk2_1hz_atomic_updates_never_touch_pose_sample_time_or_count_and_readonly_seal() {
    let writer = TrackingShmWriter::create("picotrk2-test").unwrap();
    let ro_fd = writer.export_readonly_fd().unwrap();

    // Kernel must reject PROT_WRITE MAP_SHARED on the exported read-only FD
    // SAFETY: 验证内核对只读打开句柄拒绝写映射；若意外成功也立即 munmap。
    let write_map = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size_of::<TrackingShmLayoutV2>(),
            libc::PROT_WRITE,
            libc::MAP_SHARED,
            ro_fd.as_raw_fd(),
            0,
        )
    };
    if write_map != libc::MAP_FAILED {
        unsafe {
            let _ = libc::munmap(write_map, size_of::<TrackingShmLayoutV2>());
        }
        panic!("只读导出的共享内存 FD 不应允许 PROT_WRITE MAP_SHARED 映射");
    }

    // Re-opening /proc/self/fd/<ro_fd> with O_RDWR must be denied by VFS due to 0o400 inode mode
    let proc_ro_path =
        std::ffi::CString::new(format!("/proc/self/fd/{}", ro_fd.as_raw_fd())).unwrap();
    // SAFETY: 验证 VFS 拒绝以 `O_RDWR` 重新打开 `ro_fd`；若意外成功则立即 close 并 panic。
    let reopen_rw = unsafe { libc::open(proc_ro_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if reopen_rw >= 0 {
        unsafe {
            let _ = libc::close(reopen_rw);
        }
        panic!("只读导出的共享内存 FD 不应允许通过 /proc/self/fd 以 O_RDWR 重新打开");
    }
    assert!(reopen_rw < 0);

    let reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();
    assert!(reader.read_latest_pose().is_none());

    let fixed_sample_time = MonotonicNs::from_raw_ns(987_654_321_123);
    let pose = PoseFrameData {
        sample_time: fixed_sample_time,
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 0.1,
                    y: 1.65,
                    z: -0.2,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: 0x0F,
        },
        ..PoseFrameData::default()
    };

    writer.publish_pose(42, &pose);

    let initial_pose = reader.read_latest_pose().expect("应读到已发布位姿");
    assert_eq!(initial_pose.sample_time, fixed_sample_time);
    assert_eq!(initial_pose.hmd.pose.position.y, 1.65);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 1);

    // Consecutive 1Hz ClockSync & battery updates must NEVER alter sample_time or published_pose_count
    for step in 1..=10u64 {
        writer.update_link_telemetry(-25_000 * (step as i64), 1_200 + step, 11_111_111);
        writer.update_battery(&BatteryTelemetryUpdate {
            hmd_percent: (80 + step) as u8,
            hmd_charging: step % 2 == 0,
            left_controller_percent: 65,
            left_controller_charging: false,
            right_controller_percent: 70,
            right_controller_charging: true,
        });

        let snap = reader.read_link_telemetry();
        assert_eq!(snap.session_gen, 42);
        assert_eq!(snap.ntp_offset_ns, -25_000 * (step as i64));
        assert_eq!(snap.rtt_us, 1_200 + step);
        assert_eq!(snap.display_period_ns, 11_111_111);
        assert_eq!(snap.battery.hmd_percent, (80 + step) as u8);
        assert!(snap.battery.right_controller_charging);
        assert_eq!(
            snap.published_pose_count, 1,
            "1Hz 遥测/电量更新绝不能改动 published_pose_count"
        );

        let latest = reader.read_latest_pose().expect("位姿仍应可读");
        assert_eq!(
            latest.sample_time, fixed_sample_time,
            "1Hz 遥测/电量更新绝不能改动位姿 sample_time"
        );
    }

    // clear_session() zeroes session_gen, published_pose_count, and pose slots
    writer.clear_session();
    assert_eq!(reader.read_link_telemetry().session_gen, 0);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 0);
    assert!(reader.read_latest_pose().is_none());
}

#[test]
fn picotrk2_session_disconnect_and_rapid_reconnect_isolate_pose_and_count() {
    let writer = TrackingShmWriter::create("picotrk2-gen-isolation").unwrap();
    let ro_fd = writer.export_readonly_fd().unwrap();
    let reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();

    // 1) 第 1 轮会话发布位姿
    writer.set_session_gen(1);
    let pose_round1 = PoseFrameData {
        sample_time: MonotonicNs::now(),
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 0.25,
                    y: 1.60,
                    z: -0.40,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: 0x0F,
        },
        ..PoseFrameData::default()
    };
    writer.publish_pose(1, &pose_round1);
    assert_eq!(reader.read_link_telemetry().session_gen, 1);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 1);
    assert_eq!(reader.read_latest_pose().unwrap().hmd.pose.position.x, 0.25);

    // 2) 断开连接（按世代 CAS 清理）：session_gen、published_pose_count 与双槽全部归零
    assert!(!writer.clear_session_if_gen(999));
    assert_eq!(reader.read_link_telemetry().published_pose_count, 1);
    assert!(writer.clear_session_if_gen(1));
    assert_eq!(reader.read_link_telemetry().session_gen, 0);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 0);
    assert!(reader.read_latest_pose().is_none());

    // 3) 1 秒内快速重连进入第 2 轮世代（尚无任何新位姿）：绝不能读出第 1 轮残留位姿或计数
    writer.set_session_gen(2);
    let snap_round2_empty = reader.read_link_telemetry();
    assert_eq!(snap_round2_empty.session_gen, 2);
    assert_eq!(snap_round2_empty.published_pose_count, 0);
    assert!(reader.read_latest_pose().is_none());

    // 4) 第 2 轮发布新位姿后正常恢复，且不会受到旧世代 CAS 清理干扰
    let pose_round2 = PoseFrameData {
        sample_time: MonotonicNs::now(),
        hmd: MotionPoseState {
            pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: -0.50,
                    y: 1.72,
                    z: 0.15,
                },
            },
            linear_velocity: Vec3f::default(),
            angular_velocity: Vec3f::default(),
            flags: 0x0F,
        },
        ..PoseFrameData::default()
    };
    writer.publish_pose(2, &pose_round2);
    assert!(!writer.clear_session_if_gen(1));
    assert_eq!(reader.read_link_telemetry().session_gen, 2);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 1);
    assert_eq!(
        reader.read_latest_pose().unwrap().hmd.pose.position.x,
        -0.50
    );

    // 5) 直接由世代 2 切换至世代 3（模拟同进程抢占重连）同样必须清空旧位姿与计数
    writer.set_session_gen(3);
    assert_eq!(reader.read_link_telemetry().session_gen, 3);
    assert_eq!(reader.read_link_telemetry().published_pose_count, 0);
    assert!(reader.read_latest_pose().is_none());
}

#[cfg(feature = "render")]
mod render_tests {
    use super::*;
    use pico_ipc::render::{
        CreateSessionOk, CreateSessionRequest, ImportedGpuImageDesc, RenderClientError,
        RenderHandshakeOk, RenderHandshakeRequest, RenderIpcClient, RenderOkEnvelope,
        RenderRequestEnvelope, RenderRpcError, SwapchainBacking, SwapchainSlotState,
        SwapchainSlotTracker, recv_render_request, send_render_response,
    };
    use std::os::unix::net::UnixStream;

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
}

#[cfg(feature = "control")]
mod control_tests {
    use super::*;
    use std::net::Ipv4Addr;

    use bytes::{BufMut, BytesMut};
    use pico_ipc::control::{
        ConnectionStateView, ControlClientMessage, ControlCommand, ControlHandshake,
        ControlHandshakeAck, ControlServerMessage, DaemonStateView, DesktopPortalCapabilities,
        DiagnosticFrame, DiagnosticLogEntry, DiagnosticLogLevel, DirectDisplayCapabilities,
        HostCapabilities, MAX_IPC_FRAME_LEN, OpenXrRuntimeActivationView, PendingConfirmView,
        StreamingSettings, TrackingTelemetryView, VideoAndMemoryCapabilities, VideoCodecCapability,
        VideoEncoderBackendKind, encode_control_frame, parse_manual_peer_endpoint,
        sharpen_ui_pct_to_wire, try_decode_control_frame,
    };

    #[test]
    fn host_capabilities_and_daemon_state_view_roundtrip_and_defaults() {
        let default_caps = HostCapabilities::default();
        assert!(
            default_caps
                .video_and_memory
                .available_encoder_backends
                .is_empty()
        );
        assert!(default_caps.video_and_memory.supported_codecs.is_empty());
        assert!(!default_caps.video_and_memory.vulkan_external_memory_dma_buf);
        assert!(!default_caps.desktop_portal.screencast_monitor_source);
        assert!(!default_caps.direct_display.wayland_drm_lease_available);
        assert_eq!(default_caps.direct_display.leasable_connector_count, 0);

        let probed_caps = HostCapabilities {
            video_and_memory: VideoAndMemoryCapabilities {
                available_encoder_backends: vec![VideoEncoderBackendKind::VulkanVideo],
                supported_codecs: vec![
                    VideoCodecCapability::H264,
                    VideoCodecCapability::Hevc,
                    VideoCodecCapability::Hevc10Bit,
                ],
                vulkan_external_memory_dma_buf: true,
                vulkan_external_memory_opaque_fd: true,
                vulkan_external_semaphore_fd: true,
            },
            desktop_portal: DesktopPortalCapabilities {
                screencast_monitor_source: true,
                screencast_window_source: true,
                screencast_virtual_source: false,
                screencast_multi_stream: false,
                remote_desktop_control: false,
                evdev_input_capture: true,
                pipewire_audio: true,
                wayland_clipboard: true,
                wayland_image_copy_capture: true,
                wayland_wlr_screencopy: true,
                wayland_virtual_pointer: true,
                wayland_virtual_keyboard: true,
                uinput_writable: true,
                compositor_virtual_output_ipc: false,
            },
            direct_display: DirectDisplayCapabilities {
                wayland_drm_lease_available: true,
                leasable_connector_count: 1,
            },
        };

        let view = DaemonStateView {
            revision: 9,
            manual_detect_endpoint: Some("192.168.50.16:52766".to_owned()),
            connection_state: ConnectionStateView::AwaitingWirelessConfirm(PendingConfirmView {
                request_token: 3,
                hmd_name: "PICO Space Pro".to_owned(),
                peer_ip: "192.168.51.16".to_owned(),
                remaining_ms: 24_500,
            }),
            disconnect_enabled: true,
            streaming_settings: StreamingSettings {
                developer_mode: false,
                alpha_enabled: true,
                ..StreamingSettings::default()
            },
            openxr_active_sessions: 2,
            host_capabilities: probed_caps,
            openxr_runtime: OpenXrRuntimeActivationView {
                is_pico_active: true,
                is_steamvr_active: false,
                preferred_runtime: Some(pico_ipc::control::OpenXrRuntimeChoice::OpenXr),
                active_manifest_path: Some(
                    "/home/user/.config/openxr/1/active_runtime.json".to_owned(),
                ),
                can_rollback: true,
                last_error: None,
                xrizer_detected_path: Some("/opt/xrizer".to_owned()),
                is_xrizer_active: true,
                openvr_active_runtime_path: Some("/opt/xrizer".to_owned()),
                has_pending_openvr_restore: true,
            },
            tracking_telemetry: TrackingTelemetryView {
                session_generation: 7,
                hmd_online: true,
                hmd_position: [0.1, 1.65, -0.25],
                hmd_orientation: [0.0, 0.0, 0.0, 1.0],
                left_controller_online: true,
                right_controller_online: false,
                tracking_hz: 90.0,
                published_pose_count: 12_345,
                rtt_us: 1_850,
                ntp_offset_ns: 142_962_580_948_500,
                aligned_offset_ns: 142_962_580_920_000,
                residual_offset_ns: 28_500,
                clock_synced: true,
                clock_drift_ns: -15_000,
                hand_tracking_active: true,
                eye_tracking_active: false,
                face_tracking_active: true,
            },
            streaming_telemetry: pico_ipc::control::StreamingTelemetryView {
                mode: pico_ipc::control::ActiveStreamingMode::VrStereo,
                encoder_backend: "Vulkan Video".to_owned(),
                codec_name: "H.264".to_owned(),
                visible_width: 1920,
                visible_height: 1920,
                coded_width: 1920,
                coded_height: 1920,
                active_video_tracks: 2,
                push_fps: 90.0,
                push_bitrate_kbps: 61_440,
                target_bitrate_kbps: 61_440,
                pushed_frame_count: 540,
                udp_probe_rtt_us: 3_900,
                udp_probe_loss_ratio: 0.005,
                udp_probe_active: true,
                desktop_displays: Vec::new(),
                abr_active: false,
                abr_ceiling_bitrate_kbps: 61_440,
                abr_qos_ratio: 0.95,
                ..pico_ipc::control::StreamingTelemetryView::default()
            },
            ..DaemonStateView::default()
        };

        let ack = ControlServerMessage::HandshakeAck(Box::new(ControlHandshakeAck {
            negotiated_version: IpcVersion::CURRENT,
            initial_state: view.clone(),
        }));
        let json = serde_json::to_string(&ack).unwrap();
        let decoded: ControlServerMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, ack);

        // Lossless alpha_enabled preserved inside DaemonStateView even when developer_mode is false
        if let ControlServerMessage::HandshakeAck(inner) = decoded {
            assert!(!inner.initial_state.streaming_settings.developer_mode);
            assert!(inner.initial_state.streaming_settings.alpha_enabled);
            assert!(inner.initial_state.openxr_runtime.is_pico_active);
            assert!(inner.initial_state.openxr_runtime.can_rollback);
            assert_eq!(inner.initial_state.tracking_telemetry.session_generation, 7);
            assert_eq!(
                inner.initial_state.tracking_telemetry.published_pose_count,
                12_345
            );
        } else {
            panic!("unexpected message");
        }

        // Backward-compatible deserialization when new DesktopPortalCapabilities fields are omitted
        assert!(
            view.host_capabilities
                .desktop_portal
                .supports_desktop_input_injection()
        );
        assert!(
            view.host_capabilities
                .desktop_portal
                .supports_host_input_capture()
        );
        assert!(
            !view
                .host_capabilities
                .desktop_portal
                .supports_virtual_display()
        );

        let mut dp_val = serde_json::to_value(&view.host_capabilities.desktop_portal).unwrap();
        let dp_obj = dp_val.as_object_mut().unwrap();
        dp_obj.remove("wayland_image_copy_capture");
        dp_obj.remove("wayland_wlr_screencopy");
        dp_obj.remove("wayland_virtual_pointer");
        dp_obj.remove("wayland_virtual_keyboard");
        dp_obj.remove("uinput_writable");
        dp_obj.remove("evdev_input_capture");
        dp_obj.remove("compositor_virtual_output_ipc");
        let legacy_dp: DesktopPortalCapabilities = serde_json::from_value(dp_val).unwrap();
        assert!(!legacy_dp.wayland_image_copy_capture);
        assert!(!legacy_dp.wayland_wlr_screencopy);
        assert!(!legacy_dp.wayland_virtual_pointer);
        assert!(!legacy_dp.wayland_virtual_keyboard);
        assert!(!legacy_dp.uinput_writable);
        assert!(!legacy_dp.evdev_input_capture);
        assert!(!legacy_dp.compositor_virtual_output_ipc);
        assert!(!legacy_dp.supports_desktop_input_injection());
        assert!(!legacy_dp.supports_host_input_capture());
        assert!(!legacy_dp.supports_virtual_display());

        // Backward-compatible deserialization when new TrackingTelemetryView fields are omitted
        let mut trk_val = serde_json::to_value(&view.tracking_telemetry).unwrap();
        let trk_obj = trk_val.as_object_mut().unwrap();
        trk_obj.remove("clock_synced");
        trk_obj.remove("clock_drift_ns");
        trk_obj.remove("face_tracking_active");
        let legacy_trk: TrackingTelemetryView = serde_json::from_value(trk_val).unwrap();
        assert!(!legacy_trk.clock_synced);
        assert_eq!(legacy_trk.clock_drift_ns, 0);
        assert!(!legacy_trk.face_tracking_active);

        // Friendly headset name re-export available via pico_ipc::control
        assert_eq!(
            pico_ipc::control::friendly_headset_name("swan"),
            "PICO Space Pro"
        );
        assert_eq!(
            pico_ipc::control::friendly_headset_name("B3110"),
            "PICO Space Pro"
        );
        assert_eq!(pico_ipc::control::friendly_headset_name(""), "PICO Headset");

        // Backward-compatible deserialization when new DaemonStateView fields are omitted
        let mut raw_value = serde_json::to_value(&view).unwrap();
        let obj = raw_value.as_object_mut().unwrap();
        obj.remove("openxr_runtime");
        obj.remove("tracking_telemetry");
        obj.remove("streaming_telemetry");
        let legacy_view: DaemonStateView = serde_json::from_value(raw_value).unwrap();
        assert_eq!(
            legacy_view.openxr_runtime,
            OpenXrRuntimeActivationView::default()
        );
        assert_eq!(
            legacy_view.tracking_telemetry,
            TrackingTelemetryView::default()
        );
        assert_eq!(
            legacy_view.streaming_telemetry,
            pico_ipc::control::StreamingTelemetryView::default()
        );

        // Separate lossy diagnostic frame carries dropped_logs counter
        let diag = ControlServerMessage::Diagnostic(DiagnosticFrame::LogBatch {
            dropped_logs: 17,
            entries: Vec::new(),
        });
        let diag_json = serde_json::to_string(&diag).unwrap();
        let diag_back: ControlServerMessage = serde_json::from_str(&diag_json).unwrap();
        assert_eq!(diag_back, diag);

        // High-frequency TrackingTelemetry diagnostic frame roundtrip
        let trk_diag = ControlServerMessage::Diagnostic(DiagnosticFrame::TrackingTelemetry {
            timestamp: WallUnixMs::from_raw_ms(1_700_000_000_123),
            telemetry: view.tracking_telemetry.clone(),
        });
        let trk_json = serde_json::to_string(&trk_diag).unwrap();
        let trk_back: ControlServerMessage = serde_json::from_str(&trk_json).unwrap();
        assert_eq!(trk_back, trk_diag);

        // Re-exported math helper works without pico-protocol dependency
        assert_eq!(sharpen_ui_pct_to_wire(99).unwrap(), 0.95);
    }

    #[test]
    fn control_frame_encode_decode_handles_partial_sticky_and_oversized_frames() {
        let msg1 = ControlClientMessage::Handshake(ControlHandshake {
            client_version: IpcVersion::CURRENT,
            initial_log_level: DiagnosticLogLevel::Debug,
        });
        let msg2 = ControlClientMessage::Request {
            request_id: 41,
            command: ControlCommand::SetLogLevel {
                min_level: DiagnosticLogLevel::Trace,
            },
        };
        let msg3 = ControlClientMessage::Request {
            request_id: 42,
            command: ControlCommand::ConnectManualPeer {
                peer_ip: "192.168.1.50".to_owned(),
                peer_port: Some(29345),
            },
        };
        let msg4 = ControlClientMessage::Request {
            request_id: 43,
            command: ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: true,
            },
        };

        let f1 = encode_control_frame(&msg1).unwrap();
        let f2 = encode_control_frame(&msg2).unwrap();
        let f3 = encode_control_frame(&msg3).unwrap();
        let f4 = encode_control_frame(&msg4).unwrap();

        // Verify 4-byte BE length prefix matches payload byte length
        let f1_declared = u32::from_be_bytes([f1[0], f1[1], f1[2], f1[3]]) as usize;
        assert_eq!(f1_declared, f1.len() - 4);

        // Half-packet test: feed byte-by-byte and verify buffer is never prematurely consumed
        let mut rx = BytesMut::new();
        assert_eq!(
            try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
            None
        );
        for (idx, &byte) in f1.iter().enumerate() {
            rx.put_u8(byte);
            if idx + 1 < f1.len() {
                let len_before = rx.len();
                assert_eq!(
                    try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
                    None
                );
                assert_eq!(rx.len(), len_before, "半包场景下不得消费缓冲区");
            }
        }
        assert_eq!(
            try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
            Some(msg1.clone())
        );
        assert!(rx.is_empty());

        // Sticky-packet test: 3 full frames + partial 4th frame in one buffer
        rx.extend_from_slice(&f2);
        rx.extend_from_slice(&f3);
        rx.extend_from_slice(&f4[..f4.len() - 3]);

        assert_eq!(
            try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
            Some(msg2)
        );
        assert_eq!(
            try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
            Some(msg3)
        );
        let remaining_partial = rx.len();
        assert_eq!(remaining_partial, f4.len() - 3);
        assert_eq!(
            try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
            None
        );
        assert_eq!(rx.len(), remaining_partial);

        // Complete 4th frame
        rx.extend_from_slice(&f4[f4.len() - 3..]);
        assert_eq!(
            try_decode_control_frame::<ControlClientMessage>(&mut rx).unwrap(),
            Some(msg4)
        );
        assert!(rx.is_empty());

        // Oversized header must fail immediately even when body bytes have not arrived
        let mut bad_hdr = BytesMut::new();
        bad_hdr.put_u32((MAX_IPC_FRAME_LEN + 1) as u32);
        let err = try_decode_control_frame::<ControlClientMessage>(&mut bad_hdr).unwrap_err();
        assert!(matches!(
            err,
            IpcError::FrameTooLarge {
                len,
                max: MAX_IPC_FRAME_LEN
            } if len == MAX_IPC_FRAME_LEN + 1
        ));

        // Oversized encode must fail with FrameTooLarge
        let oversized_payload = "x".repeat(MAX_IPC_FRAME_LEN + 16);
        let encode_err = encode_control_frame(&oversized_payload).unwrap_err();
        assert!(matches!(
            encode_err,
            IpcError::FrameTooLarge {
                len,
                max: MAX_IPC_FRAME_LEN
            } if len > MAX_IPC_FRAME_LEN
        ));

        // Single log diagnostic helper roundtrip through framing
        let single_log = ControlServerMessage::Diagnostic(DiagnosticFrame::single_log(
            5,
            DiagnosticLogEntry {
                timestamp: WallUnixMs::from_raw_ms(1_700_000_000_000),
                level: DiagnosticLogLevel::Warn,
                target: "pico_agent::control".to_owned(),
                message: "日志队列已发生背压丢弃".to_owned(),
            },
        ));
        let encoded_log = encode_control_frame(&single_log).unwrap();
        let mut log_buf = BytesMut::from(&encoded_log[..]);
        assert_eq!(
            try_decode_control_frame::<ControlServerMessage>(&mut log_buf).unwrap(),
            Some(single_log)
        );
    }

    #[test]
    fn diagnostic_log_level_default_ordering_and_handshake_default() {
        assert_eq!(DiagnosticLogLevel::default(), DiagnosticLogLevel::Warn);

        let levels = [
            DiagnosticLogLevel::Trace,
            DiagnosticLogLevel::Debug,
            DiagnosticLogLevel::Info,
            DiagnosticLogLevel::Warn,
            DiagnosticLogLevel::Error,
        ];

        for (i, &threshold) in levels.iter().enumerate() {
            for (j, &event) in levels.iter().enumerate() {
                assert_eq!(
                    threshold.allows(event),
                    j >= i,
                    "threshold={threshold:?} allows({event:?}) 应为 {}",
                    j >= i
                );
            }
        }

        // Legacy handshake JSON omitting initial_log_level defaults to Warn
        let legacy_hs_json = r#"{"client_version":{"major":2,"minor":0}}"#;
        let parsed_hs: ControlHandshake = serde_json::from_str(legacy_hs_json).unwrap();
        assert_eq!(parsed_hs.client_version, IpcVersion::new(2, 0));
        assert_eq!(parsed_hs.initial_log_level, DiagnosticLogLevel::Warn);

        // Explicit handshake and ConnectManualPeer(None) / SetSystemOpenXrRuntime(false) roundtrip
        let cmds = vec![
            ControlCommand::SetLogLevel {
                min_level: DiagnosticLogLevel::Warn,
            },
            ControlCommand::ConnectManualPeer {
                peer_ip: "192.168.50.16".to_owned(),
                peer_port: None,
            },
            ControlCommand::SetSystemOpenXrRuntime {
                activate_pico: false,
            },
            ControlCommand::ShutdownAgent,
        ];
        for cmd in cmds {
            let encoded = encode_control_frame(&cmd).unwrap();
            let mut buf = BytesMut::from(&encoded[..]);
            let decoded: ControlCommand = try_decode_control_frame(&mut buf).unwrap().unwrap();
            assert_eq!(decoded, cmd);
        }
    }

    #[test]
    fn parse_manual_peer_endpoint_validates_ipv4_and_optional_port() {
        assert_eq!(
            parse_manual_peer_endpoint("192.168.1.50").unwrap(),
            (Ipv4Addr::new(192, 168, 1, 50), None)
        );
        assert_eq!(
            parse_manual_peer_endpoint("  192.168.1.50:29345 \t\n").unwrap(),
            (Ipv4Addr::new(192, 168, 1, 50), Some(29345))
        );
        assert_eq!(
            parse_manual_peer_endpoint("127.0.0.1:1").unwrap(),
            (Ipv4Addr::LOCALHOST, Some(1))
        );
        assert_eq!(
            parse_manual_peer_endpoint("10.0.0.2:65535").unwrap(),
            (Ipv4Addr::new(10, 0, 0, 2), Some(65535))
        );

        let invalid_cases = [
            "",
            "   \t\n ",
            "::1",
            "[::1]",
            "[::1]:29345",
            "fe80::1",
            "localhost",
            "pico.local",
            "pico.local:29345",
            "192.168.1.256",
            "192.168.1",
            "192.168.1.50/24",
            "http://192.168.1.50:29345",
            "192.168.1.50:",
            "192.168.1.50:0",
            "192.168.1.50:0000",
            "192.168.1.50:65536",
            "192.168.1.50:99999999999",
            "192.168.1.50:+29345",
            "192.168.1.50:-1",
            "192.168.1.50:abc",
            "192.168.1.50: 29345",
            "192.168.1.50:29345:1",
        ];

        for bad in invalid_cases {
            assert!(
                parse_manual_peer_endpoint(bad).is_err(),
                "应当拒绝非法手动端点输入: {bad:?}"
            );
        }
    }

    #[test]
    fn streaming_telemetry_diagnostic_frame_and_shm_optical_facial_roundtrip() {
        use pico_ipc::control::{
            ActiveStreamingMode, ControlServerMessage, DiagnosticFrame, StreamingTelemetryView,
        };
        use pico_ipc::shm::{
            EyeFovRad, FacialSimulationState, OPTICAL_FLAG_FLOOR_HEIGHT_VALID,
            OPTICAL_FLAG_FOV_VALID, OPTICAL_FLAG_IPD_VALID, OPTICAL_FLAG_VIEW_LOCATIONS_VALID,
            OpticalConfigData, PoseFrameData, Posef, Quatf, TrackingShmReader, TrackingShmWriter,
            Vec3f,
        };
        use pico_ipc::time::{MonotonicNs, WallUnixMs};

        let st_diag = ControlServerMessage::Diagnostic(DiagnosticFrame::StreamingTelemetry {
            timestamp: WallUnixMs::from_raw_ms(1_700_000_000_555),
            telemetry: Box::new(StreamingTelemetryView {
                mode: ActiveStreamingMode::Desktop,
                encoder_backend: "Vulkan Video".to_owned(),
                codec_name: "HEVC".to_owned(),
                visible_width: 3840,
                visible_height: 2160,
                coded_width: 3840,
                coded_height: 2176,
                active_video_tracks: 1,
                push_fps: 60.0,
                push_bitrate_kbps: 79_500,
                target_bitrate_kbps: 81_920,
                pushed_frame_count: 120,
                udp_probe_rtt_us: 3_200,
                udp_probe_loss_ratio: 0.0,
                udp_probe_active: true,
                desktop_displays: Vec::new(),
                abr_active: true,
                abr_ceiling_bitrate_kbps: 81_920,
                abr_qos_ratio: 0.92,
                ..StreamingTelemetryView::default()
            }),
        });
        let raw = serde_json::to_string(&st_diag).unwrap();
        let back: ControlServerMessage = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, st_diag);

        // 缺少 ABR 字段的旧版 StreamingTelemetryView JSON 保持向后兼容反序列化
        let mut st_val = serde_json::to_value(StreamingTelemetryView {
            mode: ActiveStreamingMode::Desktop,
            encoder_backend: "Vulkan Video".to_owned(),
            codec_name: "HEVC".to_owned(),
            visible_width: 1920,
            visible_height: 1080,
            coded_width: 1920,
            coded_height: 1088,
            active_video_tracks: 1,
            push_fps: 60.0,
            push_bitrate_kbps: 20_000,
            target_bitrate_kbps: 25_000,
            pushed_frame_count: 60,
            udp_probe_rtt_us: 2_000,
            udp_probe_loss_ratio: 0.0,
            udp_probe_active: true,
            desktop_displays: Vec::new(),
            abr_active: true,
            abr_ceiling_bitrate_kbps: 40_000,
            abr_qos_ratio: 0.85,
            ..StreamingTelemetryView::default()
        })
        .unwrap();
        let st_obj = st_val.as_object_mut().unwrap();
        st_obj.remove("abr_active");
        st_obj.remove("abr_ceiling_bitrate_kbps");
        st_obj.remove("abr_qos_ratio");
        let legacy_st: StreamingTelemetryView = serde_json::from_value(st_val).unwrap();
        assert!(!legacy_st.abr_active);
        assert_eq!(legacy_st.abr_ceiling_bitrate_kbps, 0);
        assert_eq!(legacy_st.abr_qos_ratio, 0.0);

        let writer = TrackingShmWriter::create("pico-opt-facial-test").unwrap();
        let ro_fd = writer.export_readonly_fd().unwrap();
        let reader = TrackingShmReader::from_readonly_fd(ro_fd.as_fd()).unwrap();

        assert!(reader.read_optical_config().is_none());
        writer.set_session_gen(5);
        assert!(reader.read_optical_config().is_none());

        let optical = OpticalConfigData {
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
            left_view_pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: -0.031_45,
                    y: 0.0,
                    z: 0.0,
                },
            },
            right_view_pose: Posef {
                orientation: Quatf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: Vec3f {
                    x: 0.031_45,
                    y: 0.0,
                    z: 0.0,
                },
            },
            ipd_meters: 0.0629,
            floor_height_meters: -1.52,
            flags: OPTICAL_FLAG_FOV_VALID
                | OPTICAL_FLAG_IPD_VALID
                | OPTICAL_FLAG_VIEW_LOCATIONS_VALID
                | OPTICAL_FLAG_FLOOR_HEIGHT_VALID,
            _pad: 0,
        };
        writer.update_optical_config(5, &optical);
        // 写入光学参数绝不能触碰 published_pose_count
        assert_eq!(reader.read_link_telemetry().published_pose_count, 0);
        assert_eq!(reader.read_optical_config().unwrap(), optical);

        // 发布带 52 维面捕与头显原始单调纳秒时间戳的位姿帧
        let mut facial = FacialSimulationState {
            tracking_mode: 1,
            upper_face_valid: 1,
            lower_face_valid: 1,
            active: 1,
            ..FacialSimulationState::default()
        };
        facial.weights[7] = 0.85;
        facial.weights[28] = 0.92;
        let pose = PoseFrameData {
            sample_time: MonotonicNs::from_raw_ns(123_456_789),
            facial,
            headset_timestamp_ns: 106_739_308_632_249,
            ..PoseFrameData::default()
        };
        writer.publish_pose(5, &pose);
        let read_pose = reader.read_latest_pose().unwrap();
        assert_eq!(read_pose.facial.weights[7], 0.85);
        assert_eq!(read_pose.facial.weights[28], 0.92);
        assert_eq!(read_pose.headset_timestamp_ns, 106_739_308_632_249);

        // 清空会话后光学槽也必须立即失效
        writer.clear_session();
        assert!(reader.read_optical_config().is_none());
        assert!(reader.read_latest_pose().is_none());
    }
}

#[cfg(feature = "control")]
#[test]
fn streaming_settings_and_status_views_serde_default_backward_compat_and_vr_bitrate_rules() {
    use pico_ipc::control::{
        AuthorizedSessionView, DaemonStateView, DesktopDisplayStreamStatView,
        MAX_VR_BITRATE_AVC_HIGH_MBPS, MAX_VR_BITRATE_STANDARD_MBPS, MIN_VR_BITRATE_MBPS,
        StreamingSettings, StreamingTelemetryView, VrCodecPreference, VrResolutionPreset,
        clamp_vr_bitrate_mbps, friendly_headset_name, max_vr_bitrate_mbps,
        validate_vr_bitrate_mbps,
    };

    // 1) SPARROW / swan 原生头显名称映射
    assert_eq!(friendly_headset_name("swan"), "PICO Space Pro");
    assert_eq!(friendly_headset_name("SWAN"), "PICO Space Pro");
    assert_eq!(friendly_headset_name("SPARROW"), "PICO 4 Ultra");
    assert_eq!(friendly_headset_name("sparrow"), "PICO 4 Ultra");

    // 2) 旧版 StreamingSettings JSON（缺失 4 个 VR 游戏显示新字段）必须无损反序列化并填充原生默认值
    let legacy_streaming_json = r#"{
        "desktop_sharpen_pct": 80,
        "desktop_mipmap_bias": -0.35,
        "desktop_clipboard": true,
        "game_performance_panel": true,
        "game_asw": false,
        "game_sharpen_pct": 75,
        "game_super_resolution": false,
        "game_color_mode": "default",
        "game_gamma_ui": 1.0,
        "developer_mode": false,
        "alpha_enabled": false,
        "depth_enabled": false,
        "vst_chroma_key": null,
        "game_hand_tracking": false,
        "game_controller_sensitivity_pct": 50,
        "game_face_tracking": "Off",
        "game_runtime": "steamxr",
        "game_auto_bitrate": true,
        "audio_desktop_spatial_enabled": true,
        "audio_mic_enabled": true,
        "audio_output": "both"
    }"#;
    let decoded: StreamingSettings = serde_json::from_str(legacy_streaming_json)
        .expect("旧版 StreamingSettings JSON 必须向后兼容");
    assert_eq!(decoded.desktop_sharpen_pct, 80);
    assert_eq!(decoded.game_resolution, VrResolutionPreset::Sd);
    assert_eq!(decoded.game_codec, VrCodecPreference::Avc);
    assert!(decoded.game_frame_buffer);
    assert_eq!(decoded.active_game_bitrate_mbps(), 60);
    assert!(decoded.validate().is_ok());

    // 3) 旧版 AuthorizedSessionView / StreamingTelemetryView / DaemonStateView JSON（缺失新增状态字段）必须向后兼容
    let legacy_auth_json = r#"{
        "hmd_name": "PICO 4 Ultra",
        "peer_ip": "192.168.51.20",
        "pch_active": true,
        "virtual_display_count": 1,
        "hmd_battery_percent": 85,
        "is_dp_vr": false
    }"#;
    let auth: AuthorizedSessionView = serde_json::from_str(legacy_auth_json)
        .expect("旧版 AuthorizedSessionView JSON 必须向后兼容");
    assert_eq!(auth.left_controller_battery_percent, None);
    assert_eq!(auth.right_controller_battery_percent, None);

    let legacy_stream_tele_json = r#"{
        "mode": "Desktop",
        "encoder_backend": "VA-API",
        "codec_name": "HEVC",
        "visible_width": 1920,
        "visible_height": 1080,
        "coded_width": 1920,
        "coded_height": 1088,
        "active_video_tracks": 1,
        "push_fps": 60.0,
        "push_bitrate_kbps": 18000,
        "target_bitrate_kbps": 20000,
        "pushed_frame_count": 300,
        "udp_probe_rtt_us": 2500,
        "udp_probe_loss_ratio": 0.0,
        "udp_probe_active": true
    }"#;
    let stream_tele: StreamingTelemetryView = serde_json::from_str(legacy_stream_tele_json)
        .expect("旧版 StreamingTelemetryView JSON 必须向后兼容");
    assert!(stream_tele.desktop_displays.is_empty());

    let mut legacy_daemon_val = serde_json::to_value(DaemonStateView::default()).unwrap();
    legacy_daemon_val
        .as_object_mut()
        .unwrap()
        .remove("host_gpu_name");
    let daemon: DaemonStateView =
        serde_json::from_value(legacy_daemon_val).expect("旧版 DaemonStateView JSON 必须向后兼容");
    assert_eq!(daemon.host_gpu_name, None);
    assert!(daemon.streaming_telemetry.desktop_displays.is_empty());

    // 4) 新字段完整往返序列化
    let with_displays = StreamingTelemetryView {
        target_fps: 60,
        hmd_reported_fps: 60,
        wifi_band: Some("5 GHz".to_owned()),
        wifi_channel: Some("149".to_owned()),
        wifi_link_speed: Some("1200 Mbps".to_owned()),
        wifi_rssi_dbm: Some(-48),
        wifi_rssi_raw: Some("-48 dBm".to_owned()),
        desktop_displays: vec![DesktopDisplayStreamStatView {
            display_name: "DP-1".to_owned(),
            width: 2560,
            height: 1440,
            fps: 60,
            target_fps: 60,
        }],
        ..StreamingTelemetryView::default()
    };
    let roundtrip: StreamingTelemetryView =
        serde_json::from_str(&serde_json::to_string(&with_displays).unwrap()).unwrap();
    assert_eq!(roundtrip.desktop_displays.len(), 1);
    assert_eq!(roundtrip.desktop_displays[0].display_name, "DP-1");
    assert_eq!(roundtrip.desktop_displays[0].fps, 60);
    assert_eq!(roundtrip.desktop_displays[0].target_fps, 60);
    assert_eq!(roundtrip.wifi_band.as_deref(), Some("5 GHz"));
    assert_eq!(roundtrip.wifi_link_speed.as_deref(), Some("1200 Mbps"));
    assert_eq!(roundtrip.wifi_rssi_dbm, Some(-48));

    // 5) 8 档清晰度默认推荐码率、高画质风险档位判定与 AVC 1000 Mbps / 其余 600 Mbps 边界校验
    let expected_presets = [
        (VrResolutionPreset::Smooth, 1728, 20, false, false),
        (VrResolutionPreset::Sd, 1920, 60, false, false),
        (VrResolutionPreset::Hd, 2208, 100, false, true),
        (VrResolutionPreset::Uhd, 2592, 150, false, true),
        (VrResolutionPreset::Ultra, 3120, 150, true, true),
        (VrResolutionPreset::UltraPlus, 3480, 150, true, true),
        (VrResolutionPreset::Legend, 4320, 150, true, true),
        (VrResolutionPreset::LegendPlus, 5184, 150, true, true),
    ];
    assert_eq!(VrResolutionPreset::ALL.len(), 8);
    for (preset, side, rec_mbps, risk, allows_1000) in expected_presets {
        assert_eq!(preset.eye_pixels(), side);
        assert_eq!(preset.default_bitrate_mbps(), rec_mbps);
        assert_eq!(preset.is_high_quality_risk(), risk);
        assert_eq!(preset.allows_1000_mbps_for_avc(), allows_1000);
        assert_eq!(
            max_vr_bitrate_mbps(preset, VrCodecPreference::Avc),
            if allows_1000 {
                MAX_VR_BITRATE_AVC_HIGH_MBPS
            } else {
                MAX_VR_BITRATE_STANDARD_MBPS
            }
        );
        for other_codec in [
            VrCodecPreference::Hevc,
            VrCodecPreference::Hevc10Bit,
            VrCodecPreference::Av1,
        ] {
            assert_eq!(
                max_vr_bitrate_mbps(preset, other_codec),
                MAX_VR_BITRATE_STANDARD_MBPS
            );
        }
    }

    assert_eq!(
        clamp_vr_bitrate_mbps(VrResolutionPreset::Hd, VrCodecPreference::Avc, 5),
        MIN_VR_BITRATE_MBPS
    );
    assert_eq!(
        clamp_vr_bitrate_mbps(VrResolutionPreset::Hd, VrCodecPreference::Avc, 1500),
        MAX_VR_BITRATE_AVC_HIGH_MBPS
    );
    assert_eq!(
        clamp_vr_bitrate_mbps(VrResolutionPreset::Sd, VrCodecPreference::Avc, 800),
        MAX_VR_BITRATE_STANDARD_MBPS
    );
    assert_eq!(
        clamp_vr_bitrate_mbps(VrResolutionPreset::Legend, VrCodecPreference::Hevc, 800),
        MAX_VR_BITRATE_STANDARD_MBPS
    );
    assert!(validate_vr_bitrate_mbps(VrResolutionPreset::Hd, VrCodecPreference::Avc, 950).is_ok());
    assert!(validate_vr_bitrate_mbps(VrResolutionPreset::Sd, VrCodecPreference::Avc, 650).is_err());
    assert!(
        validate_vr_bitrate_mbps(VrResolutionPreset::Legend, VrCodecPreference::Av1, 650).is_err()
    );

    // 6) 按清晰度档位独立记忆码率 + 切编码方式自动钳制 + 重置恢复默认
    let mut s = StreamingSettings::default();
    assert!(s.is_game_display_default());
    assert!(s.is_audio_default());

    s.set_game_resolution_and_clamp(VrResolutionPreset::Hd);
    assert_eq!(s.active_game_bitrate_mbps(), 100);
    assert_eq!(s.set_active_game_bitrate_mbps(850), 850);

    // 切到标清时标清依然记忆自己的 60 Mbps；再切回高清仍记得 850 Mbps
    s.set_game_resolution_and_clamp(VrResolutionPreset::Sd);
    assert_eq!(s.active_game_bitrate_mbps(), 60);
    assert_eq!(s.set_active_game_bitrate_mbps(120), 120);

    s.set_game_resolution_and_clamp(VrResolutionPreset::Hd);
    assert_eq!(s.active_game_bitrate_mbps(), 850);

    // 高清 + AVC 850 Mbps 切至 HEVC 时自动裁剪到 600 Mbps 并保持校验合法
    let clamped = s.set_game_codec_and_clamp(VrCodecPreference::Hevc);
    assert_eq!(clamped, 600);
    assert_eq!(s.active_game_bitrate_mbps(), 600);
    assert!(s.validate().is_ok());
    assert!(!s.is_game_display_default());

    // 重置游戏显示后各档记忆码率一并恢复默认值
    s.reset_game_display_defaults();
    assert!(s.is_game_display_default());
    assert_eq!(s.game_resolution, VrResolutionPreset::Sd);
    assert_eq!(s.game_codec, VrCodecPreference::Avc);
    assert!(s.game_frame_buffer);
    assert_eq!(s.game_bitrate.get(VrResolutionPreset::Hd), 100);
    assert_eq!(s.game_bitrate.get(VrResolutionPreset::Sd), 60);
}

#[cfg(feature = "control")]
#[test]
fn posix_locale_env_priority_parsing_and_ui_language_ipc_backward_compat() {
    use std::collections::HashMap;

    use pico_ipc::control::{
        ControlCommand, DaemonStateView, UiLanguagePreference, UiLocale, contains_cjk,
        parse_posix_locale_tag, resolve_locale_from_env_lookup,
    };

    let lookup_from = |pairs: &[(&str, &str)]| {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        resolve_locale_from_env_lookup(UiLanguagePreference::Auto, |k| map.get(k).cloned())
    };

    // 1) Tag parsing rules
    for zh_tag in [
        "zh_CN.UTF-8",
        "zh_CN",
        "zh-CN",
        "zh_Hans",
        "zh-Hans-CN",
        "zh",
        "ZH_cn.utf8",
    ] {
        assert_eq!(
            parse_posix_locale_tag(zh_tag),
            UiLocale::ZhCn,
            "tag {zh_tag} should map to ZhCn"
        );
    }
    for en_tag in [
        "en_US.UTF-8",
        "en_GB",
        "C",
        "C.UTF-8",
        "POSIX",
        "fr_FR.UTF-8",
        "",
        "   ",
    ] {
        assert_eq!(
            parse_posix_locale_tag(en_tag),
            UiLocale::En,
            "tag {en_tag} should map to En"
        );
    }

    // 2) Env priority: LC_ALL > LC_MESSAGES > LANG > LANGUAGE (skip empty)
    assert_eq!(
        lookup_from(&[
            ("LC_ALL", "en_US.UTF-8"),
            ("LC_MESSAGES", "zh_CN.UTF-8"),
            ("LANG", "zh_CN.UTF-8"),
            ("LANGUAGE", "zh_CN:en_US"),
        ]),
        UiLocale::En
    );
    assert_eq!(
        lookup_from(&[
            ("LC_ALL", ""),
            ("LC_MESSAGES", "zh_CN.UTF-8"),
            ("LANG", "en_US.UTF-8"),
        ]),
        UiLocale::ZhCn
    );
    assert_eq!(
        lookup_from(&[
            ("LC_ALL", "   "),
            ("LC_MESSAGES", ""),
            ("LANG", "zh_Hans.UTF-8"),
            ("LANGUAGE", "en_US"),
        ]),
        UiLocale::ZhCn
    );
    assert_eq!(
        lookup_from(&[("LANG", ""), ("LANGUAGE", "zh_CN:en_US")]),
        UiLocale::ZhCn
    );
    assert_eq!(lookup_from(&[("LANGUAGE", ":zh_CN:en_US")]), UiLocale::ZhCn);
    assert_eq!(lookup_from(&[("LANGUAGE", "en_US:zh_CN")]), UiLocale::En);
    assert_eq!(lookup_from(&[("LANG", "C")]), UiLocale::En);
    assert_eq!(lookup_from(&[]), UiLocale::En);

    // 3) UiLanguagePreference resolution and legacy JSON backward-compat
    assert_eq!(
        UiLanguagePreference::ZhCn.resolve_with(|_| Some("en_US.UTF-8".to_owned())),
        UiLocale::ZhCn
    );
    assert_eq!(
        UiLanguagePreference::En.resolve_with(|_| Some("zh_CN.UTF-8".to_owned())),
        UiLocale::En
    );
    assert_eq!(
        UiLanguagePreference::Auto
            .resolve_with(|k| (k == "LANG").then(|| "zh_CN.UTF-8".to_owned())),
        UiLocale::ZhCn
    );

    let mut raw = serde_json::to_value(DaemonStateView::default()).unwrap();
    raw.as_object_mut().unwrap().remove("ui_language");
    let legacy: DaemonStateView = serde_json::from_value(raw).unwrap();
    assert_eq!(legacy.ui_language, UiLanguagePreference::Auto);

    let cmd = ControlCommand::SetUiLanguage(UiLanguagePreference::En);
    let cmd_json = serde_json::to_string(&cmd).unwrap();
    let cmd_back: ControlCommand = serde_json::from_str(&cmd_json).unwrap();
    assert_eq!(cmd_back, cmd);

    assert!(contains_cjk("简体中文"));
    assert!(!contains_cjk("English ASCII 123 !@#"));

    // 4) VideoAndMemoryCapabilities supported_codecs directly represents verified Vulkan Video codecs
    use pico_ipc::control::{
        VideoAndMemoryCapabilities, VideoCodecCapability, VideoEncoderBackendKind,
    };
    let legacy_vm_json = r#"{
        "available_encoder_backends": ["VulkanVideo"],
        "supported_codecs": ["H264", "Hevc", "Hevc10Bit"],
        "vulkan_external_memory_dma_buf": true,
        "vulkan_external_memory_opaque_fd": false,
        "vulkan_external_semaphore_fd": true
    }"#;
    let legacy_vm: VideoAndMemoryCapabilities = serde_json::from_str(legacy_vm_json).unwrap();
    assert_eq!(
        legacy_vm.available_encoder_backends,
        vec![VideoEncoderBackendKind::VulkanVideo]
    );
    assert_eq!(
        legacy_vm.supported_codecs,
        vec![
            VideoCodecCapability::H264,
            VideoCodecCapability::Hevc,
            VideoCodecCapability::Hevc10Bit,
        ]
    );
}

#[cfg(feature = "control")]
#[test]
fn openxr_runtime_activation_view_pure_decision_matrix() {
    use pico_ipc::control::{OpenXrRuntimeActivationView, OpenXrRuntimeChoice};

    let mk = |is_pico_active: bool,
              is_steamvr_active: bool,
              preferred_runtime: Option<OpenXrRuntimeChoice>,
              can_rollback: bool| OpenXrRuntimeActivationView {
        is_pico_active,
        is_steamvr_active,
        preferred_runtime,
        active_manifest_path: None,
        can_rollback,
        last_error: None,
        ..OpenXrRuntimeActivationView::default()
    };

    // 1) 无 SteamVR 且无可回滚备份（can_rollback == false）
    let no_steam_empty = mk(false, false, None, false);
    assert!(no_steam_empty.is_choice_disabled(OpenXrRuntimeChoice::SteamXr));
    assert!(!no_steam_empty.is_choice_disabled(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(no_steam_empty.effective_active_or_preferred(), None);
    assert!(no_steam_empty.is_unconfigured_display(true));
    assert!(!no_steam_empty.is_unconfigured_display(false));
    assert!(!no_steam_empty.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(!no_steam_empty.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(!no_steam_empty.is_choice_selected(false, OpenXrRuntimeChoice::SteamXr));
    assert_eq!(no_steam_empty.mismatch_repair_target(true), None);

    // 无 SteamVR 但历史配置曾落盘 SteamXr、磁盘为空：应展示为未配置，不误报修复，但磁盘若已激活 PICO 则修复配置对齐为 OpenXr
    let no_steam_pref_steam_empty = mk(false, false, Some(OpenXrRuntimeChoice::SteamXr), false);
    assert_eq!(
        no_steam_pref_steam_empty.effective_active_or_preferred(),
        None
    );
    assert!(no_steam_pref_steam_empty.is_unconfigured_display(true));
    assert!(!no_steam_pref_steam_empty.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert_eq!(no_steam_pref_steam_empty.mismatch_repair_target(true), None);

    let no_steam_pref_steam_pico_on_disk =
        mk(true, false, Some(OpenXrRuntimeChoice::SteamXr), false);
    assert_eq!(
        no_steam_pref_steam_pico_on_disk.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    assert_eq!(
        no_steam_pref_steam_pico_on_disk.mismatch_repair_target(false),
        None
    );

    // 2) 本机有 SteamVR（can_rollback == true），但磁盘为 Monado/缺失，且用户从未显式落盘（preferred_runtime == None）
    let monado_unconfigured = mk(false, false, None, true);
    assert!(!monado_unconfigured.is_choice_disabled(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(monado_unconfigured.effective_active_or_preferred(), None);
    assert!(monado_unconfigured.is_unconfigured_display(true));
    assert!(!monado_unconfigured.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(!monado_unconfigured.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    // 离线态回退选中默认 SteamXr
    assert!(monado_unconfigured.is_choice_selected(false, OpenXrRuntimeChoice::SteamXr));
    assert!(!monado_unconfigured.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert!(!monado_unconfigured.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(monado_unconfigured.mismatch_repair_target(true), None);

    // 3) 用户从未显式落盘（None），但磁盘原本已指向 PICO XR 或 SteamVR
    let unconfigured_pico_disk = mk(true, false, None, false);
    assert_eq!(
        unconfigured_pico_disk.effective_active_or_preferred(),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    assert!(!unconfigured_pico_disk.is_unconfigured_display(true));
    assert!(unconfigured_pico_disk.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(!unconfigured_pico_disk.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(unconfigured_pico_disk.mismatch_repair_target(true), None);

    let unconfigured_steam_disk = mk(false, true, None, true);
    assert_eq!(
        unconfigured_steam_disk.effective_active_or_preferred(),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert!(!unconfigured_steam_disk.is_unconfigured_display(true));
    assert!(unconfigured_steam_disk.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(!unconfigured_steam_disk.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(unconfigured_steam_disk.mismatch_repair_target(true), None);

    // 4) 已显式配置 OpenXr：一致 vs 磁盘被外部改写失步修复
    let configured_pico_ok = mk(true, false, Some(OpenXrRuntimeChoice::OpenXr), true);
    assert!(configured_pico_ok.is_choice_selected(true, OpenXrRuntimeChoice::OpenXr));
    assert!(configured_pico_ok.is_choice_selected(false, OpenXrRuntimeChoice::OpenXr));
    assert!(configured_pico_ok.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert!(!configured_pico_ok.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(configured_pico_ok.mismatch_repair_target(true), None);

    let configured_pico_drifted = mk(false, true, Some(OpenXrRuntimeChoice::OpenXr), true);
    assert!(!configured_pico_drifted.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(
        configured_pico_drifted.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );

    // 4b) 已配置 OpenXr 且 active_runtime.json 指向 PICO，但本机已装 xrizer 且 openvrpaths.vrpath 尚未指向 xrizer：
    //     允许再次点选 PICO XR 接管并在诊断页暴露重写修复目标
    let pico_xrizer_pending = OpenXrRuntimeActivationView {
        is_pico_active: true,
        preferred_runtime: Some(OpenXrRuntimeChoice::OpenXr),
        xrizer_detected_path: Some("/opt/xrizer".to_owned()),
        is_xrizer_active: false,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(!pico_xrizer_pending.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(
        pico_xrizer_pending.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::OpenXr)
    );
    let pico_xrizer_active = OpenXrRuntimeActivationView {
        is_xrizer_active: true,
        ..pico_xrizer_pending
    };
    assert!(pico_xrizer_active.is_choice_unchanged(OpenXrRuntimeChoice::OpenXr));
    assert_eq!(pico_xrizer_active.mismatch_repair_target(true), None);

    // 4c) 已配置 SteamXr 且 active_runtime.json 指向 SteamVR，但 openvrpaths.vrpath 仍残留指向 xrizer：
    //     暴露修复目标并允许重新切回还原
    let steam_xrizer_leftover = OpenXrRuntimeActivationView {
        is_pico_active: false,
        is_steamvr_active: true,
        preferred_runtime: Some(OpenXrRuntimeChoice::SteamXr),
        can_rollback: true,
        xrizer_detected_path: Some("/opt/xrizer".to_owned()),
        is_xrizer_active: true,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(!steam_xrizer_leftover.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        steam_xrizer_leftover.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );

    // 4d) xrizer 已被卸载（xrizer_detected_path = None, is_xrizer_active = false），
    //     但磁盘仍残留 .pico-rs-backup 或接管元数据（has_pending_openvr_restore = true）：
    //     绝不能判为 unchanged，必须继续暴露 SteamXr 还原修复入口
    let steam_uninstalled_pending_restore = OpenXrRuntimeActivationView {
        is_pico_active: false,
        is_steamvr_active: true,
        preferred_runtime: Some(OpenXrRuntimeChoice::SteamXr),
        can_rollback: true,
        xrizer_detected_path: None,
        is_xrizer_active: false,
        has_pending_openvr_restore: true,
        ..OpenXrRuntimeActivationView::default()
    };
    assert!(!steam_uninstalled_pending_restore.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        steam_uninstalled_pending_restore.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert_eq!(configured_pico_drifted.mismatch_repair_target(false), None);

    // 5) 已显式配置 SteamXr：一致 vs 磁盘被改为 PICO 或 Monado/缺失
    let configured_steam_ok = mk(false, true, Some(OpenXrRuntimeChoice::SteamXr), true);
    assert!(configured_steam_ok.is_choice_selected(true, OpenXrRuntimeChoice::SteamXr));
    assert!(configured_steam_ok.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(configured_steam_ok.mismatch_repair_target(true), None);

    let configured_steam_drifted_to_pico =
        mk(true, false, Some(OpenXrRuntimeChoice::SteamXr), true);
    assert!(!configured_steam_drifted_to_pico.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        configured_steam_drifted_to_pico.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );

    let configured_steam_drifted_to_monado =
        mk(false, false, Some(OpenXrRuntimeChoice::SteamXr), true);
    assert_eq!(
        configured_steam_drifted_to_monado.effective_active_or_preferred(),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
    assert!(!configured_steam_drifted_to_monado.is_choice_unchanged(OpenXrRuntimeChoice::SteamXr));
    assert_eq!(
        configured_steam_drifted_to_monado.mismatch_repair_target(true),
        Some(OpenXrRuntimeChoice::SteamXr)
    );
}

#[cfg(feature = "control")]
#[test]
fn stage_b_host_input_capture_ipc_state_and_legacy_compat() {
    use pico_ipc::control::{DaemonStateView, HostInputCaptureStateView, TrackingTelemetryView};

    // 1) HostInputCaptureStateView roundtrip inside DaemonStateView (read-only runtime state only)
    let state = DaemonStateView {
        host_input_capture: HostInputCaptureStateView {
            backend_name: Some("Wayland Layer Shell + Pointer Lock".to_owned()),
        },
        ..DaemonStateView::default()
    };
    let encoded = serde_json::to_string(&state).unwrap();
    let decoded: DaemonStateView = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.host_input_capture, state.host_input_capture);
    assert!(!encoded.contains("\"trigger_edge\""));
    assert!(!encoded.contains("\"active\""));

    // 2) Legacy JSON containing removed `enabled`, `active`, and `trigger_edge` fields deserializes cleanly
    //    and re-serialization omits them.
    let legacy_capture_json = r#"{
        "enabled": false,
        "active": true,
        "backend_name": "Wayland Layer Shell + Pointer Lock",
        "trigger_edge": "manual_only"
    }"#;
    let parsed_capture: HostInputCaptureStateView =
        serde_json::from_str(legacy_capture_json).unwrap();
    assert_eq!(
        parsed_capture.backend_name.as_deref(),
        Some("Wayland Layer Shell + Pointer Lock")
    );
    let reserialized_capture = serde_json::to_string(&parsed_capture).unwrap();
    assert!(!reserialized_capture.contains("enabled"));
    assert!(!reserialized_capture.contains("active"));
    assert!(!reserialized_capture.contains("trigger_edge"));

    // 3) Legacy DaemonStateView JSON without host_input_capture deserializes cleanly to defaults
    let mut raw = serde_json::to_value(DaemonStateView::default()).unwrap();
    raw.as_object_mut().unwrap().remove("host_input_capture");
    let legacy: DaemonStateView = serde_json::from_value(raw).unwrap();
    assert_eq!(
        legacy.host_input_capture,
        HostInputCaptureStateView::default()
    );
    assert!(legacy.host_input_capture.backend_name.is_none());

    // 4) TrackingTelemetryView roundtrip & legacy JSON without aligned_offset_ns/residual_offset_ns
    let mut raw_tracking = serde_json::to_value(TrackingTelemetryView {
        ntp_offset_ns: 142_962_580_948_500,
        aligned_offset_ns: 142_962_580_900_000,
        residual_offset_ns: 48_500,
        clock_synced: true,
        ..TrackingTelemetryView::default()
    })
    .unwrap();
    let rt_tracking: TrackingTelemetryView = serde_json::from_value(raw_tracking.clone()).unwrap();
    assert_eq!(rt_tracking.aligned_offset_ns, 142_962_580_900_000);
    assert_eq!(rt_tracking.residual_offset_ns, 48_500);

    raw_tracking
        .as_object_mut()
        .unwrap()
        .remove("aligned_offset_ns");
    raw_tracking
        .as_object_mut()
        .unwrap()
        .remove("residual_offset_ns");
    let legacy_tracking: TrackingTelemetryView = serde_json::from_value(raw_tracking).unwrap();
    assert_eq!(legacy_tracking.aligned_offset_ns, 0);
    assert_eq!(legacy_tracking.residual_offset_ns, 0);
    assert_eq!(legacy_tracking.ntp_offset_ns, 142_962_580_948_500);
}

#[cfg(feature = "control")]
#[test]
fn stage_c_virtual_display_ipc_state_roundtrip_and_legacy_compat() {
    use pico_ipc::control::{DaemonStateView, VirtualDisplayStateView};

    let state = DaemonStateView {
        virtual_display: VirtualDisplayStateView {
            available: true,
            backend_name: Some("XDG ScreenCast Portal (Virtual)".to_owned()),
        },
        ..DaemonStateView::default()
    };
    let encoded = serde_json::to_string(&state).unwrap();
    let decoded: DaemonStateView = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.virtual_display, state.virtual_display);
    assert!(decoded.virtual_display.available);
    assert!(!encoded.contains("\"active_count\""));

    // Unsupported environment defaults honestly
    let unsupported = DaemonStateView::default();
    assert!(!unsupported.virtual_display.available);
    assert!(unsupported.virtual_display.backend_name.is_none());

    // Legacy DaemonStateView JSON without virtual_display field deserializes cleanly to defaults
    let mut raw = serde_json::to_value(DaemonStateView::default()).unwrap();
    raw.as_object_mut().unwrap().remove("virtual_display");
    let legacy: DaemonStateView = serde_json::from_value(raw).unwrap();
    assert_eq!(legacy.virtual_display, VirtualDisplayStateView::default());
    assert!(!legacy.virtual_display.available);
    assert!(legacy.virtual_display.backend_name.is_none());
}
