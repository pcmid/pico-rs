use std::os::unix::io::AsFd;
use std::os::unix::net::UnixListener;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self};

use openxr_sys::{
    ApplicationInfo, CURRENT_API_VERSION, Duration, EventDataBuffer, EventDataSessionStateChanged,
    FrameState, Handle, Instance, InstanceCreateFlags, InstanceCreateInfo,
    ReferenceSpaceCreateInfo, ReferenceSpaceType, Result as XrResult, SessionState, Space, Time,
    pfn,
};
use pico_ipc::render::{
    AcquireSwapchainImageOk, CreateSessionOk, CreateSwapchainOk, DestroySessionOk,
    DestroySwapchainOk, EndSessionOk, ReleaseSwapchainImageOk, RenderHandshakeOk, RenderOkEnvelope,
    RenderRequestEnvelope, SwapchainBacking, WaitFrameOk, WaitSwapchainImageOk,
    recv_render_request, send_render_response,
};
use pico_ipc::shm::TrackingShmWriter;
use pico_ipc::time::MonotonicNs;
use pico_ipc::version::IpcVersion;

use openxr_pico::ipc::ENV_OPENXR_SOCKET;

use crate::harness::*;

#[test]
fn swapchain_acquire_reserves_inflight_slots_and_wait_returns_timeout_expired_until_consumed() {
    let server = MockRenderServer::start("sc-inflight-wait", 1);
    *server.control.defer_end_frame_consume.lock().unwrap() = true;
    let gipa = negotiate_gipa();
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless"])
        .expect("创建实例失败");
    let (_sys_id, sess) = create_headless_session(gipa, inst);

    let create_space: pfn::CreateReferenceSpace =
        unsafe { load_fn(gipa, inst, c"xrCreateReferenceSpace") };
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let acquire_sc: pfn::AcquireSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrAcquireSwapchainImage") };
    let wait_sc: pfn::WaitSwapchainImage = unsafe { load_fn(gipa, inst, c"xrWaitSwapchainImage") };
    let release_sc: pfn::ReleaseSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrReleaseSwapchainImage") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let destroy_space: pfn::DestroySpace = unsafe { load_fn(gipa, inst, c"xrDestroySpace") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let space_ci = ReferenceSpaceCreateInfo {
        ty: ReferenceSpaceCreateInfo::TYPE,
        next: ptr::null(),
        reference_space_type: ReferenceSpaceType::LOCAL,
        pose_in_reference_space: identity_xr_pose(),
    };
    let mut local_space = Space::NULL;
    assert_eq!(
        unsafe { create_space(sess, &raw const space_ci, &raw mut local_space) },
        XrResult::SUCCESS
    );

    let sc_ci = openxr_sys::SwapchainCreateInfo {
        ty: openxr_sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SwapchainCreateFlags::EMPTY,
        usage_flags: openxr_sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43,
        sample_count: 1,
        width: 512,
        height: 512,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    let mut sc = openxr_sys::Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sc_ci, &raw mut sc) },
        XrResult::SUCCESS
    );

    let submit_frame = |display_t: i64| {
        *server.control.next_wait_frame_time.lock().unwrap() = MonotonicNs::from_raw_ns(display_t);
        let mut fs = FrameState {
            ty: FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: Time::from_nanos(0),
            predicted_display_period: Duration::from_nanos(0),
            should_render: openxr_sys::Bool32::from_raw(0),
        };
        assert_eq!(
            unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
            XrResult::SUCCESS
        );
        assert_eq!(unsafe { begin_frame(sess, ptr::null()) }, XrResult::SUCCESS);
        let mut idx = u32::MAX;
        assert_eq!(
            unsafe { acquire_sc(sc, ptr::null(), &raw mut idx) },
            XrResult::SUCCESS
        );
        let wi = openxr_sys::SwapchainImageWaitInfo {
            ty: openxr_sys::SwapchainImageWaitInfo::TYPE,
            next: ptr::null(),
            timeout: Duration::from_nanos(1_000_000),
        };
        assert_eq!(unsafe { wait_sc(sc, &raw const wi) }, XrResult::SUCCESS);
        assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);

        let view = openxr_sys::CompositionLayerProjectionView {
            ty: openxr_sys::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: identity_xr_pose(),
            fov: openxr_sys::Fovf {
                angle_left: -0.8,
                angle_right: 0.8,
                angle_up: 0.8,
                angle_down: -0.8,
            },
            sub_image: openxr_sys::SwapchainSubImage {
                swapchain: sc,
                image_rect: openxr_sys::Rect2Di {
                    offset: openxr_sys::Offset2Di { x: 0, y: 0 },
                    extent: openxr_sys::Extent2Di {
                        width: 512,
                        height: 512,
                    },
                },
                image_array_index: 0,
            },
        };
        let views = [view, view];
        let layer = openxr_sys::CompositionLayerProjection {
            ty: openxr_sys::CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: openxr_sys::CompositionLayerFlags::EMPTY,
            space: local_space,
            view_count: 2,
            views: views.as_ptr(),
        };
        let layer_ptr = (&raw const layer).cast::<openxr_sys::CompositionLayerBaseHeader>();
        let end_info = openxr_sys::FrameEndInfo {
            ty: openxr_sys::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: fs.predicted_display_time,
            environment_blend_mode: openxr_sys::EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: &raw const layer_ptr,
        };
        assert_eq!(
            unsafe { end_frame(sess, &raw const end_info) },
            XrResult::SUCCESS
        );
        idx
    };

    // MockSwapchain 共 2 个槽位：连续提交 2 帧且服务端暂不归还，全部 2 个槽位进入 InFlightConsumer
    assert_eq!(submit_frame(100_000_000), 0);
    assert_eq!(submit_frame(111_111_111), 1);

    // 1) 按 OpenXR 1.0 Section 10.7，两槽均处于 InFlightConsumer 时 Acquire 不得报 ERROR_CALL_ORDER_INVALID，而是预约最早在途槽位
    let mut reserved0 = u32::MAX;
    let mut reserved1 = u32::MAX;
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut reserved0) },
        XrResult::SUCCESS
    );
    assert_eq!(reserved0, 0);
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut reserved1) },
        XrResult::SUCCESS
    );
    assert_eq!(reserved1, 1);

    // 2) 当全部 2 槽都已被应用 Acquire 且未 Release 时，第 3 次 Acquire 必须返回 ERROR_CALL_ORDER_INVALID
    let mut overflow = u32::MAX;
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut overflow) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // 3) 服务端尚未 complete_consume 时，xrWaitSwapchainImage 必须返回 XR_TIMEOUT_EXPIRED，且禁止提前 Release
    let zero_wait = openxr_sys::SwapchainImageWaitInfo {
        ty: openxr_sys::SwapchainImageWaitInfo::TYPE,
        next: ptr::null(),
        timeout: Duration::from_nanos(0),
    };
    assert_eq!(
        unsafe { wait_sc(sc, &raw const zero_wait) },
        XrResult::TIMEOUT_EXPIRED
    );
    assert_eq!(
        unsafe { release_sc(sc, ptr::null()) },
        XrResult::ERROR_CALL_ORDER_INVALID
    );

    // 4) 服务端完成消费归还后，下一次 xrWaitSwapchainImage 继续等待同一队首槽位并返回 XR_SUCCESS
    *server.control.flush_deferred_consume.lock().unwrap() = true;
    assert_eq!(
        unsafe { wait_sc(sc, &raw const zero_wait) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);
    assert_eq!(
        unsafe { wait_sc(sc, &raw const zero_wait) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);

    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_space(local_space) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}

#[test]
fn xr_wait_frame_throttles_by_display_period_and_end_session_resets_frame_state_and_exits() {
    let gipa = negotiate_gipa();
    let server = MockRenderServer::start("pacing-exit", 1);
    let inst = server
        .create_instance_with_exts(gipa, &[c"XR_MND_headless"])
        .expect("创建实例失败");
    let (_sys_id, sess) = create_headless_session(gipa, inst);

    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let begin_frame: pfn::BeginFrame = unsafe { load_fn(gipa, inst, c"xrBeginFrame") };
    let end_frame: pfn::EndFrame = unsafe { load_fn(gipa, inst, c"xrEndFrame") };
    let request_exit: pfn::RequestExitSession =
        unsafe { load_fn(gipa, inst, c"xrRequestExitSession") };
    let end_session: pfn::EndSession = unsafe { load_fn(gipa, inst, c"xrEndSession") };
    let begin_session: pfn::BeginSession = unsafe { load_fn(gipa, inst, c"xrBeginSession") };
    let poll_event: pfn::PollEvent = unsafe { load_fn(gipa, inst, c"xrPollEvent") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    // 清空初始事件队列
    loop {
        let mut ev = EventDataBuffer {
            ty: EventDataBuffer::TYPE,
            next: ptr::null_mut(),
            varying: [0; 4000],
        };
        if unsafe { poll_event(inst, &raw mut ev) } != XrResult::SUCCESS {
            break;
        }
    }

    // 连续跑 4 帧（90Hz ~ 11.11ms/帧）：首帧零延迟，后续 3 次间隔累计至少 >= 28ms
    let t_start = std::time::Instant::now();
    for _ in 0..4 {
        let mut fs = FrameState {
            ty: FrameState::TYPE,
            next: ptr::null_mut(),
            predicted_display_time: Time::from_nanos(0),
            predicted_display_period: Duration::from_nanos(0),
            should_render: openxr_sys::Bool32::from_raw(0),
        };
        assert_eq!(
            unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
            XrResult::SUCCESS
        );
        assert_eq!(unsafe { begin_frame(sess, ptr::null()) }, XrResult::SUCCESS);
        let end_info = openxr_sys::FrameEndInfo {
            ty: openxr_sys::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: fs.predicted_display_time,
            environment_blend_mode: openxr_sys::EnvironmentBlendMode::OPAQUE,
            layer_count: 0,
            layers: ptr::null(),
        };
        assert_eq!(
            unsafe { end_frame(sess, &raw const end_info) },
            XrResult::SUCCESS
        );
    }
    let elapsed = t_start.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_millis(28),
        "4 paced frames at ~90Hz must take >= 28ms instead of spinning unconstrained; got {elapsed:?}"
    );

    // 模拟未 EndFrame 的半帧状态后执行 RequestExitSession -> STOPPING -> EndSession：
    // 必须推进至 IDLE -> EXITING（使 hello_xr 正常退出而不死循环重启），且服务端同步重置帧状态。
    let mut fs_half = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs_half) },
        XrResult::SUCCESS
    );
    assert_eq!(unsafe { request_exit(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { end_session(sess) }, XrResult::SUCCESS);

    let mut states = Vec::new();
    loop {
        let mut ev = EventDataBuffer {
            ty: EventDataBuffer::TYPE,
            next: ptr::null_mut(),
            varying: [0; 4000],
        };
        if unsafe { poll_event(inst, &raw mut ev) } != XrResult::SUCCESS {
            break;
        }
        if ev.ty == EventDataSessionStateChanged::TYPE {
            let sc_ev = unsafe { &*((&raw const ev).cast::<EventDataSessionStateChanged>()) };
            states.push(sc_ev.state);
        }
    }
    assert_eq!(
        states,
        vec![
            SessionState::VISIBLE,
            SessionState::SYNCHRONIZED,
            SessionState::STOPPING,
            SessionState::IDLE,
            SessionState::EXITING
        ],
        "xrRequestExitSession + xrEndSession from FOCUSED must step down VISIBLE -> SYNCHRONIZED -> STOPPING -> IDLE -> EXITING"
    );

    let _ = begin_session;
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
}

#[test]
fn concurrent_wait_swapchain_image_does_not_block_sibling_thread_frame_rpcs_via_render_ipc_pool() {
    let gipa = negotiate_gipa();
    let dir = TestTempDir::new("concurrent-ipc-pool");
    let sock_path = dir.path().join("openxr.sock");
    let listener = UnixListener::bind(&sock_path).expect("绑定并发测试 openxr.sock 失败");
    let shm_writer =
        Arc::new(TrackingShmWriter::create("pico-oxr-concurrent-pool").expect("创建 SHM 失败"));

    let expected_token = [0xA5u8; 16];
    let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
    let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
    let attached_handshakes = Arc::new(AtomicU64::new(0));
    let attached_bg = Arc::clone(&attached_handshakes);
    let shm_bg = Arc::clone(&shm_writer);

    let server_thread = thread::spawn(move || {
        let (stream0, _) = listener
            .accept()
            .expect("accept primary openxr pool connection");
        let shm0 = Arc::clone(&shm_bg);
        let parked0 = parked_tx.clone();
        let h0 = thread::spawn(move || {
            while let Ok((req, _fds)) = recv_render_request(&stream0) {
                match req {
                    RenderRequestEnvelope::Handshake(hs) => {
                        assert_eq!(hs.attach_client_token, None);
                        let ro_fd = shm0.export_readonly_fd().unwrap();
                        let ok = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: IpcVersion::CURRENT,
                            runtime_name: "pico-rs-pool-test".to_owned(),
                            client_token: Some(expected_token),
                            recommended_eye_width: 0,
                            recommended_eye_height: 0,
                        }));
                        send_render_response(&stream0, &ok, &[ro_fd.as_fd()]).unwrap();
                    }
                    RenderRequestEnvelope::CreateSession(_) => {
                        let ok = Ok(RenderOkEnvelope::CreateSession(CreateSessionOk {
                            session_id: 1,
                        }));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::CreateSwapchain(_) => {
                        let ok = Ok(RenderOkEnvelope::CreateSwapchain(CreateSwapchainOk {
                            swapchain_id: 10,
                            backing: SwapchainBacking::MetadataOnly { slot_count: 2 },
                        }));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::AcquireSwapchainImage(_) => {
                        let ok = Ok(RenderOkEnvelope::AcquireSwapchainImage(
                            AcquireSwapchainImageOk { slot_index: 0 },
                        ));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::WaitSwapchainImage(_) => {
                        // Park socket 0 until Thread B finishes its WaitFrame RPC on socket 1!
                        let _ = parked0.send(());
                        let _ = wake_rx.recv_timeout(std::time::Duration::from_secs(3));
                        let ok = Ok(RenderOkEnvelope::WaitSwapchainImage(WaitSwapchainImageOk {
                            slot_index: 0,
                            timed_out: false,
                        }));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::ReleaseSwapchainImage(_) => {
                        let ok = Ok(RenderOkEnvelope::ReleaseSwapchainImage(
                            ReleaseSwapchainImageOk {
                                released_slot_index: 0,
                            },
                        ));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::DestroySwapchain(_) => {
                        let ok = Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::DestroySession(_) => {
                        let ok = Ok(RenderOkEnvelope::DestroySession(DestroySessionOk));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::EndSession(_) => {
                        let ok = Ok(RenderOkEnvelope::EndSession(EndSessionOk));
                        send_render_response(&stream0, &ok, &[]).unwrap();
                    }
                    other => panic!("unexpected request on parked primary socket: {other:?}"),
                }
            }
        });

        // Accept secondary pooled connection while primary socket is blocked inside WaitSwapchainImage!
        let (stream1, _) = listener
            .accept()
            .expect("accept secondary pooled openxr connection");
        let h1 = thread::spawn(move || {
            while let Ok((req, _fds)) = recv_render_request(&stream1) {
                match req {
                    RenderRequestEnvelope::Handshake(hs) => {
                        assert_eq!(hs.attach_client_token, Some(expected_token));
                        attached_bg.fetch_add(1, Ordering::AcqRel);
                        let ok = Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                            negotiated_version: IpcVersion::CURRENT,
                            runtime_name: "pico-rs-pool-test".to_owned(),
                            client_token: Some(expected_token),
                            recommended_eye_width: 0,
                            recommended_eye_height: 0,
                        }));
                        send_render_response(&stream1, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::WaitFrame(_) => {
                        let ok = Ok(RenderOkEnvelope::WaitFrame(WaitFrameOk {
                            predicted_display_time: MonotonicNs::now()
                                .saturating_add_ns(11_111_111),
                            predicted_display_period_ns: 11_111_111,
                            should_render: true,
                        }));
                        send_render_response(&stream1, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::DestroySwapchain(_) => {
                        let ok = Ok(RenderOkEnvelope::DestroySwapchain(DestroySwapchainOk));
                        send_render_response(&stream1, &ok, &[]).unwrap();
                    }
                    RenderRequestEnvelope::DestroySession(_) => {
                        let ok = Ok(RenderOkEnvelope::DestroySession(DestroySessionOk));
                        send_render_response(&stream1, &ok, &[]).unwrap();
                    }
                    _ => {}
                }
            }
        });

        let _ = h0.join();
        let _ = h1.join();
    });

    let inst = {
        let _guard = ENV_SOCKET_LOCK.lock().unwrap();
        // SAFETY: serialized under ENV_SOCKET_LOCK in test process.
        unsafe { std::env::set_var(ENV_OPENXR_SOCKET, &sock_path) };
        let create_instance: pfn::CreateInstance =
            unsafe { load_fn(gipa, Instance::NULL, c"xrCreateInstance") };
        let ext = c"XR_MND_headless".as_ptr();
        let ci = InstanceCreateInfo {
            ty: InstanceCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: InstanceCreateFlags::EMPTY,
            application_info: ApplicationInfo {
                application_name: copy_name("pool-test"),
                application_version: 1,
                engine_name: copy_name("pico-test"),
                engine_version: 1,
                api_version: CURRENT_API_VERSION,
            },
            enabled_api_layer_count: 0,
            enabled_api_layer_names: ptr::null(),
            enabled_extension_count: 1,
            enabled_extension_names: &raw const ext,
        };
        let mut out = Instance::NULL;
        assert_eq!(
            unsafe { create_instance(&raw const ci, &raw mut out) },
            XrResult::SUCCESS
        );
        unsafe { std::env::remove_var(ENV_OPENXR_SOCKET) };
        out
    };

    let (_sys_id, sess) = create_headless_session(gipa, inst);
    let create_sc: pfn::CreateSwapchain = unsafe { load_fn(gipa, inst, c"xrCreateSwapchain") };
    let acquire_sc: pfn::AcquireSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrAcquireSwapchainImage") };
    let wait_sc: pfn::WaitSwapchainImage = unsafe { load_fn(gipa, inst, c"xrWaitSwapchainImage") };
    let release_sc: pfn::ReleaseSwapchainImage =
        unsafe { load_fn(gipa, inst, c"xrReleaseSwapchainImage") };
    let wait_frame: pfn::WaitFrame = unsafe { load_fn(gipa, inst, c"xrWaitFrame") };
    let destroy_sc: pfn::DestroySwapchain = unsafe { load_fn(gipa, inst, c"xrDestroySwapchain") };
    let destroy_sess: pfn::DestroySession = unsafe { load_fn(gipa, inst, c"xrDestroySession") };
    let destroy_inst: pfn::DestroyInstance = unsafe { load_fn(gipa, inst, c"xrDestroyInstance") };

    let sci = openxr_sys::SwapchainCreateInfo {
        ty: openxr_sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: openxr_sys::SwapchainCreateFlags::EMPTY,
        usage_flags: openxr_sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
        format: 43,
        sample_count: 1,
        width: 128,
        height: 128,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    let mut sc = openxr_sys::Swapchain::NULL;
    assert_eq!(
        unsafe { create_sc(sess, &raw const sci, &raw mut sc) },
        XrResult::SUCCESS
    );
    let mut idx = u32::MAX;
    assert_eq!(
        unsafe { acquire_sc(sc, ptr::null(), &raw mut idx) },
        XrResult::SUCCESS
    );

    // Thread A parks inside xrWaitSwapchainImage (holding socket 0, NOT locking the whole pool!)
    let sc_raw = sc.into_raw();
    let waiter_thread = thread::spawn(move || {
        let sc_h = openxr_sys::Swapchain::from_raw(sc_raw);
        let wi = openxr_sys::SwapchainImageWaitInfo {
            ty: openxr_sys::SwapchainImageWaitInfo::TYPE,
            next: ptr::null(),
            timeout: Duration::from_nanos(2_000_000_000),
        };
        unsafe { wait_sc(sc_h, &raw const wi) }
    });

    parked_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("Thread A must reach server WaitSwapchainImage");

    // While Thread A is parked on socket 0, Thread B calls xrWaitFrame concurrently -> opens attached socket 1 and completes without waiting on Thread A!
    let t_b = std::time::Instant::now();
    let mut fs = FrameState {
        ty: FrameState::TYPE,
        next: ptr::null_mut(),
        predicted_display_time: Time::from_nanos(0),
        predicted_display_period: Duration::from_nanos(0),
        should_render: openxr_sys::Bool32::from_raw(0),
    };
    assert_eq!(
        unsafe { wait_frame(sess, ptr::null(), &raw mut fs) },
        XrResult::SUCCESS
    );
    assert!(
        t_b.elapsed() < std::time::Duration::from_millis(300),
        "xrWaitFrame on sibling thread must not block behind xrWaitSwapchainImage"
    );
    assert_eq!(attached_handshakes.load(Ordering::Acquire), 1);

    // Unblock Thread A and verify clean completion
    wake_tx.send(()).unwrap();
    assert_eq!(waiter_thread.join().unwrap(), XrResult::SUCCESS);
    assert_eq!(unsafe { release_sc(sc, ptr::null()) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sc(sc) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_sess(sess) }, XrResult::SUCCESS);
    assert_eq!(unsafe { destroy_inst(inst) }, XrResult::SUCCESS);
    drop(shm_writer);
    let _ = server_thread.join();
}
