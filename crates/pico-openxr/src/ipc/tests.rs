use super::*;

#[test]
fn all_render_client_errors_map_to_explicit_non_success_xr_results() {
    let cases = [
        (
            RenderClientError::Server(RenderRpcError::VersionMismatch {
                detail: "v1".to_owned(),
            }),
            false,
            XrResult::ERROR_RUNTIME_UNAVAILABLE,
        ),
        (
            RenderClientError::Server(RenderRpcError::InvalidSession { session_id: 1 }),
            true,
            XrResult::ERROR_SESSION_LOST,
        ),
        (
            RenderClientError::Server(RenderRpcError::InvalidSwapchain { swapchain_id: 2 }),
            true,
            XrResult::ERROR_HANDLE_INVALID,
        ),
        (
            RenderClientError::Server(RenderRpcError::InvalidSlotTransition {
                detail: "bad".to_owned(),
            }),
            true,
            XrResult::ERROR_CALL_ORDER_INVALID,
        ),
        (
            RenderClientError::Server(RenderRpcError::ProtocolViolation {
                detail: "bad".to_owned(),
            }),
            true,
            XrResult::ERROR_VALIDATION_FAILURE,
        ),
        (
            RenderClientError::Server(RenderRpcError::Internal {
                detail: "err".to_owned(),
            }),
            true,
            XrResult::ERROR_RUNTIME_FAILURE,
        ),
        (
            RenderClientError::Transport(IpcError::UnexpectedEof),
            true,
            XrResult::ERROR_SESSION_LOST,
        ),
        (
            RenderClientError::Transport(IpcError::UnexpectedEof),
            false,
            XrResult::ERROR_INSTANCE_LOST,
        ),
        (
            RenderClientError::UnexpectedResponseVariant {
                expected: "WaitFrame",
                actual: "BeginFrame",
            },
            true,
            XrResult::ERROR_RUNTIME_FAILURE,
        ),
        (
            RenderClientError::MissingExpectedFd("shm"),
            false,
            XrResult::ERROR_RUNTIME_FAILURE,
        ),
    ];

    for (err, scoped, expected) in cases {
        let mapped = map_render_error(&err, scoped);
        assert_ne!(mapped, XrResult::SUCCESS);
        assert_eq!(mapped, expected);
    }
}

#[test]
fn connect_attached_client_failure_marks_pool_transport_lost_and_maps_by_scope() {
    use pico_ipc::render::{RenderOkEnvelope, recv_render_request, send_render_response};
    use std::os::unix::net::UnixListener;

    for (scoped, expected_err) in [
        (true, XrResult::ERROR_SESSION_LOST),
        (false, XrResult::ERROR_INSTANCE_LOST),
    ] {
        let (c1, _s1) = UnixStream::pair().unwrap();
        let missing_path = std::env::temp_dir().join(format!(
            "pico-oxr-missing-{}-{}.sock",
            std::process::id(),
            scoped as u8
        ));
        let _ = std::fs::remove_file(&missing_path);
        let pool = RenderIpcPool::new(
            vec![missing_path],
            "unit-test".to_owned(),
            RenderIpcClient::new(c1),
            Some([0x5A; 16]),
        );

        // 模拟主连接已在另一线程借出在途（live_conns == 1，idle 为空），此时第二线程建附加连接失败
        let held_primary = pool.checkout(scoped).unwrap();
        let attach_err = pool
            .checkout(scoped)
            .err()
            .expect("missing socket must fail");
        assert_eq!(attach_err, expected_err);
        assert!(pool.state.lock().unwrap().transport_lost);

        // 即使原主连接随后归还，因池已标记 transport_lost，连接被丢弃且后续请求一致返回 LOST
        pool.checkin(Some(held_primary));
        assert_eq!(pool.state.lock().unwrap().live_conns, 0);
        assert_eq!(pool.checkout(scoped).err(), Some(expected_err));
    }

    // 服务端对附加连接返回 ProtocolViolation 时，同样统一标记 transport_lost 并按 session_scoped 映射
    let sock_path =
        std::env::temp_dir().join(format!("pico-oxr-proto-reject-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).unwrap();
    let srv = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let _ = recv_render_request(&stream).unwrap();
        let resp: Result<RenderOkEnvelope, RenderRpcError> =
            Err(RenderRpcError::ProtocolViolation {
                detail: "expired attach token".to_owned(),
            });
        send_render_response(&stream, &resp, &[]).unwrap();
    });

    let (c2, _s2) = UnixStream::pair().unwrap();
    let pool2 = RenderIpcPool::new(
        vec![sock_path.clone()],
        "unit-test".to_owned(),
        RenderIpcClient::new(c2),
        Some([0x7B; 16]),
    );
    let held = pool2.checkout(true).unwrap();
    assert_eq!(
        pool2.checkout(true).err(),
        Some(XrResult::ERROR_SESSION_LOST)
    );
    assert!(pool2.state.lock().unwrap().transport_lost);
    pool2.checkin(Some(held));
    assert_eq!(
        pool2.checkout(false).err(),
        Some(XrResult::ERROR_INSTANCE_LOST)
    );
    srv.join().unwrap();
    let _ = std::fs::remove_file(&sock_path);
}

#[test]
fn socket_candidates_fallback_order_and_pool_attached_connect_via_state_fallback() {
    use pico_ipc::render::{
        RenderHandshakeOk, RenderOkEnvelope, recv_render_request, send_render_response,
    };
    use std::os::unix::net::UnixListener;

    // 1) 显式 PICO_OPENXR_SOCKET 严格唯一，不追加回退路径
    let explicit = resolve_openxr_socket_candidates_from_env(
        Some(OsString::from("/tmp/explicit/openxr.sock")),
        Some(OsString::from("/tmp/run")),
        Some(OsString::from("/run/user/1000")),
        None,
        Some(OsString::from("/tmp/state")),
        Some(OsString::from("/home/tester")),
    )
    .unwrap();
    assert_eq!(explicit, vec![PathBuf::from("/tmp/explicit/openxr.sock")]);

    // 2) 未设显式 socket 时按主路径 -> XDG_STATE_HOME/pico-rs/openxr.sock 排序
    let ordered = resolve_openxr_socket_candidates_from_env(
        None,
        None,
        Some(OsString::from("/run/user/1000")),
        None,
        Some(OsString::from("/tmp/iso-state")),
        Some(OsString::from("/home/tester")),
    )
    .unwrap();
    assert_eq!(
        ordered,
        vec![
            PathBuf::from("/run/user/1000/pico-rs/openxr.sock"),
            PathBuf::from("/tmp/iso-state/pico-rs/openxr.sock"),
        ]
    );

    // 3) 容器内未设 XDG_RUNTIME_DIR 时，仍可直接返回 HOME/.local/state/pico-rs/openxr.sock
    let container_only_home = resolve_openxr_socket_candidates_from_env(
        None,
        None,
        None,
        None,
        None,
        Some(OsString::from("/home/tester")),
    )
    .unwrap();
    assert_eq!(
        container_only_home,
        vec![PathBuf::from(
            "/home/tester/.local/state/pico-rs/openxr.sock"
        )]
    );

    // 3b) 显式指定 PICO_RS_RUNTIME_DIR 且未设 PICO_RS_STATE_DIR 时，绝不追加宿主默认 state 回退候选
    let isolated_runtime_only = resolve_openxr_socket_candidates_from_env(
        None,
        Some(OsString::from("/tmp/iso-run")),
        Some(OsString::from("/run/user/1000")),
        None,
        Some(OsString::from("/tmp/host-state")),
        Some(OsString::from("/home/tester")),
    )
    .unwrap();
    assert_eq!(
        isolated_runtime_only,
        vec![PathBuf::from("/tmp/iso-run/openxr.sock")]
    );

    // 显式同时提供 PICO_RS_RUNTIME_DIR 与 PICO_RS_STATE_DIR 时，允许按序回退到显式 state 目录
    let isolated_both = resolve_openxr_socket_candidates_from_env(
        None,
        Some(OsString::from("/tmp/iso-run")),
        Some(OsString::from("/run/user/1000")),
        Some(OsString::from("/tmp/iso-state")),
        Some(OsString::from("/tmp/host-state")),
        Some(OsString::from("/home/tester")),
    )
    .unwrap();
    assert_eq!(
        isolated_both,
        vec![
            PathBuf::from("/tmp/iso-run/openxr.sock"),
            PathBuf::from("/tmp/iso-state/openxr.sock"),
        ]
    );

    // 4) 主路径不可达时，RenderIpcPool 附加连接池同样自动走回退路径成功 attach
    let tmp_dir =
        std::env::temp_dir().join(format!("pico-oxr-fallback-pool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let missing_primary = tmp_dir.join("missing-run/openxr.sock");
    let fallback_sock = tmp_dir.join("state-openxr.sock");
    let listener = UnixListener::bind(&fallback_sock).unwrap();

    let expected_token = [0x42u8; 16];
    let srv = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let (req, _fds) = recv_render_request(&stream).unwrap();
        match req {
            pico_ipc::render::RenderRequestEnvelope::Handshake(hs) => {
                assert_eq!(hs.attach_client_token, Some(expected_token));
            }
            other => panic!("expected Handshake, got {other:?}"),
        }
        let resp: Result<RenderOkEnvelope, RenderRpcError> =
            Ok(RenderOkEnvelope::Handshake(RenderHandshakeOk {
                negotiated_version: IpcVersion::CURRENT,
                runtime_name: "pico-rs".to_owned(),
                recommended_eye_width: 1920,
                recommended_eye_height: 1920,
                client_token: Some(expected_token),
            }));
        send_render_response(&stream, &resp, &[]).unwrap();
    });

    let (c_primary, _s_primary) = UnixStream::pair().unwrap();
    let pool = RenderIpcPool::new(
        vec![missing_primary, fallback_sock.clone()],
        "fallback-pool-test".to_owned(),
        RenderIpcClient::new(c_primary),
        Some(expected_token),
    );
    let held_primary = pool.checkout(true).unwrap();
    let attached = pool
        .checkout(true)
        .expect("RenderIpcPool must establish attached connection via state fallback socket");
    pool.checkin(Some(attached));
    pool.checkin(Some(held_primary));
    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
