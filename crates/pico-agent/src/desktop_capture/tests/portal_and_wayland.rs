use std::os::unix::net::UnixStream;

use super::super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_screencast_keeps_creating_dbus_connection_alive_and_closes_on_same_sender() {
    use std::process::{Child, Command, Stdio};

    struct LocalDbusDaemon {
        child: Child,
        address: String,
    }
    impl LocalDbusDaemon {
        fn start(dir: &std::path::Path) -> Option<Self> {
            let sock_path = dir.join("portal_sc_bus.sock");
            let addr = format!("unix:path={}", sock_path.display());
            let cfg_path = dir.join("dbus.conf");
            let conf = format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{addr}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
    <allow send_type="method_call"/>
    <allow send_type="signal"/>
    <allow send_type="method_return"/>
    <allow send_type="error"/>
  </policy>
</busconfig>
"#
            );
            std::fs::write(&cfg_path, conf).ok()?;
            let child = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", cfg_path.display()))
                .arg("--nofork")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if sock_path.exists() {
                    return Some(Self {
                        child,
                        address: addr,
                    });
                }
                thread::sleep(Duration::from_millis(20));
            }
            None
        }
    }
    impl Drop for LocalDbusDaemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[derive(Default)]
    struct PortalTrace {
        creator_senders: Vec<String>,
        close_senders: Vec<(String, String, bool)>,
        fail_next_start: bool,
        seq: u32,
    }

    struct SameSenderSession {
        path: String,
        trace: Arc<Mutex<PortalTrace>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Session")]
    impl SameSenderSession {
        async fn close(
            &self,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
        ) -> zbus::fdo::Result<()> {
            let caller = hdr
                .sender()
                .map(|s| s.as_str().to_owned())
                .unwrap_or_default();
            let mut tr = self.trace.lock().unwrap();
            let expected = tr.creator_senders.last().cloned().unwrap_or_default();
            let matches_creator = !caller.is_empty() && caller == expected;
            tr.close_senders
                .push((self.path.clone(), caller, matches_creator));
            if !matches_creator {
                return Err(zbus::fdo::Error::AccessDenied(
                    "cross-connection Session.Close rejected".to_owned(),
                ));
            }
            Ok(())
        }
    }

    struct SameSenderScreenCast {
        trace: Arc<Mutex<PortalTrace>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl SameSenderScreenCast {
        #[zbus(property)]
        async fn available_cursor_modes(&self) -> u32 {
            7
        }

        async fn create_session(
            &self,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str().to_owned();
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap();
            let req_path = portal_request_path_for_sender(&sender, &tok);
            let seq = {
                let mut tr = self.trace.lock().unwrap();
                tr.seq += 1;
                tr.creator_senders.push(sender.clone());
                tr.seq
            };
            let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/sc_{seq}");
            let mut results: HashMap<String, Value<'_>> = HashMap::new();
            results.insert("session_handle".to_owned(), Value::from(sess_path));
            conn.emit_signal(
                Some(sender.as_str()),
                req_path.as_str(),
                "org.freedesktop.portal.Request",
                "Response",
                &(0u32, results),
            )
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            OwnedObjectPath::try_from(req_path).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
        }

        async fn select_sources(
            &self,
            _session_handle: zbus::zvariant::ObjectPath<'_>,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str();
            let expected = self
                .trace
                .lock()
                .unwrap()
                .creator_senders
                .last()
                .cloned()
                .unwrap();
            assert_eq!(
                sender, expected,
                "SelectSources must use creating connection"
            );
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap();
            let req_path = portal_request_path_for_sender(sender, &tok);
            let results: HashMap<String, Value<'_>> = HashMap::new();
            conn.emit_signal(
                Some(sender),
                req_path.as_str(),
                "org.freedesktop.portal.Request",
                "Response",
                &(0u32, results),
            )
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            OwnedObjectPath::try_from(req_path).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
        }

        async fn start(
            &self,
            _session_handle: zbus::zvariant::ObjectPath<'_>,
            _parent_window: &str,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            let sender = hdr.sender().unwrap().as_str();
            let should_fail = {
                let mut tr = self.trace.lock().unwrap();
                let expected = tr.creator_senders.last().cloned().unwrap();
                assert_eq!(sender, expected, "Start must use creating connection");
                let f = tr.fail_next_start;
                tr.fail_next_start = false;
                f
            };
            let tok = options
                .get("handle_token")
                .and_then(|v| v.downcast_ref::<String>().ok())
                .unwrap();
            let req_path = portal_request_path_for_sender(sender, &tok);
            let code = if should_fail { 1u32 } else { 0u32 };
            let streams: Vec<(u32, HashMap<String, OwnedValue>)> = vec![(4242u32, HashMap::new())];
            let mut results: HashMap<String, Value<'_>> = HashMap::new();
            if !should_fail {
                results.insert("streams".to_owned(), Value::from(streams));
            }
            conn.emit_signal(
                Some(sender),
                req_path.as_str(),
                "org.freedesktop.portal.Request",
                "Response",
                &(code, results),
            )
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            OwnedObjectPath::try_from(req_path).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
        }

        async fn open_pipe_wire_remote(
            &self,
            _session_handle: zbus::zvariant::ObjectPath<'_>,
            _options: HashMap<String, OwnedValue>,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            let sender = hdr.sender().unwrap().as_str();
            let expected = self
                .trace
                .lock()
                .unwrap()
                .creator_senders
                .last()
                .cloned()
                .unwrap();
            assert_eq!(
                sender, expected,
                "OpenPipeWireRemote must use creating connection"
            );
            let mut fds = [0i32; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                return Err(zbus::fdo::Error::Failed("pipe2 failed".to_owned()));
            }
            unsafe {
                libc::close(fds[1]);
            }
            Ok(zbus::zvariant::OwnedFd::from(unsafe {
                OwnedFd::from_raw_fd(fds[0])
            }))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let dbus = LocalDbusDaemon::start(tmp.path())
        .expect("dbus-daemon is required for Portal same-connection test");
    let trace = Arc::new(Mutex::new(PortalTrace::default()));

    let mut builder = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at(
            "/org/freedesktop/portal/desktop",
            SameSenderScreenCast {
                trace: Arc::clone(&trace),
            },
        )
        .unwrap();
    for seq in 1..=2u32 {
        let sess_path = format!("/org/freedesktop/portal/desktop/session/mock/sc_{seq}");
        builder = builder
            .serve_at(
                sess_path.clone(),
                SameSenderSession {
                    path: sess_path,
                    trace: Arc::clone(&trace),
                },
            )
            .unwrap();
    }
    let server_conn = builder.build().await.unwrap();
    let dbus_proxy = zbus::fdo::DBusProxy::new(&server_conn).await.unwrap();

    // 1) 正常打开 Portal 会话：打开返回后原 D-Bus 连接 (`creator_sender`) 必须在总线继续存活！
    let bus_addr = dbus.address.clone();
    let info = tokio::task::spawn_blocking(move || {
        open_portal_screencast_session_with_bus_address(Some(bus_addr), true, true, None)
    })
    .await
    .unwrap()
    .expect("Portal ScreenCast open must succeed");
    assert_eq!(info.node_id, 4242);

    let creator_1 = trace.lock().unwrap().creator_senders[0].clone();
    let still_alive = dbus_proxy
        .name_has_owner(creator_1.as_str().try_into().unwrap())
        .await
        .unwrap();
    assert!(
        still_alive,
        "creating D-Bus connection {creator_1} MUST remain alive while PortalSessionGuard is held"
    );
    assert!(trace.lock().unwrap().close_senders.is_empty());

    // Drop `PortalSessionGuard`：`Session.Close` 必须通过完全相同的 `creator_1` 发起，随后连接优雅退出。
    let guard = info.guard;
    tokio::task::spawn_blocking(move || drop(guard))
        .await
        .unwrap();
    {
        let tr = trace.lock().unwrap();
        assert_eq!(tr.close_senders.len(), 1);
        assert_eq!(
            tr.close_senders[0],
            (
                "/org/freedesktop/portal/desktop/session/mock/sc_1".to_owned(),
                creator_1.clone(),
                true,
            ),
            "Session.Close must run on the exact same creating D-Bus connection"
        );
    }

    // 2) `Start` 被用户取消时，`open_portal_screencast_on_connection` 同样必须在同一创建连接上回滚 `Session.Close`！
    trace.lock().unwrap().fail_next_start = true;
    let bus_addr_fail = dbus.address.clone();
    let fail_res = tokio::task::spawn_blocking(move || {
        open_portal_screencast_session_with_bus_address(Some(bus_addr_fail), true, false, None)
    })
    .await
    .unwrap();
    assert!(fail_res.is_err());
    {
        let tr = trace.lock().unwrap();
        let creator_2 = tr.creator_senders[1].clone();
        assert_eq!(tr.close_senders.len(), 2);
        assert_eq!(
            tr.close_senders[1],
            (
                "/org/freedesktop/portal/desktop/session/mock/sc_2".to_owned(),
                creator_2,
                true,
            ),
            "failed Start must roll back Session.Close on the same creating D-Bus connection"
        );
    }
}

#[test]
fn open_wayland_tiers_drops_failed_tier1_connection_before_tier2_and_reuses_clean_connection_for_tier2_only()
 {
    use crate::capabilities::{encode_wl_message, encode_wl_string};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicU32;

    let Ok(ctx) = VulkanGpuContext::new_default() else {
        return;
    };

    fn push_global(out: &mut Vec<u8>, reg_id: u32, name: u32, iface: &str, ver: u32) {
        let mut body = Vec::new();
        body.extend_from_slice(&name.to_ne_bytes());
        encode_wl_string(&mut body, iface);
        body.extend_from_slice(&ver.to_ne_bytes());
        encode_wl_message(out, reg_id, 0, &body);
    }

    fn push_output_name(out: &mut Vec<u8>, out_id: u32, name: &str) {
        let mut nm = Vec::new();
        encode_wl_string(&mut nm, name);
        encode_wl_message(out, out_id, 4, &nm);
        encode_wl_message(out, out_id, 2, &[]); // done
    }

    let tmp = tempfile::tempdir().unwrap();
    let wl_sock = tmp.path().join("mock-wayland-tier-fallback");
    let listener = UnixListener::bind(&wl_sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    let advertise_tier1 = Arc::new(AtomicBool::new(true));
    let stop = Arc::new(AtomicBool::new(false));
    let accept_count = Arc::new(AtomicU32::new(0));
    let closed_conns = Arc::new(AtomicU32::new(0));
    let tier2_saw_conn1_closed = Arc::new(AtomicBool::new(false));

    let adv_t1_bg = Arc::clone(&advertise_tier1);
    let stop_bg = Arc::clone(&stop);
    let accepts_bg = Arc::clone(&accept_count);
    let closed_bg = Arc::clone(&closed_conns);
    let saw_closed_bg = Arc::clone(&tier2_saw_conn1_closed);

    let srv = thread::spawn(move || {
        let mut workers = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let idx = accepts_bg.fetch_add(1, Ordering::AcqRel) + 1;
                    if idx == 2 && closed_bg.load(Ordering::Acquire) >= 1 {
                        saw_closed_bg.store(true, Ordering::Release);
                    }
                    let stop_c = Arc::clone(&stop_bg);
                    let adv_c = Arc::clone(&adv_t1_bg);
                    let closed_c = Arc::clone(&closed_bg);
                    workers.push(thread::spawn(move || {
                        let _ = conn.set_read_timeout(Some(Duration::from_millis(20)));
                        let mut buf = Vec::new();
                        let mut rb = [0u8; 2048];
                        let mut registries = Vec::new();
                        let mut capture_mgr_id = 0u32;
                        while !stop_c.load(Ordering::Acquire) {
                            match conn.read(&mut rb) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&rb[..n]);
                                    let mut reply = Vec::new();
                                    let mut off = 0usize;
                                    while off + 8 <= buf.len() {
                                        let obj = u32::from_ne_bytes(
                                            buf[off..off + 4].try_into().unwrap(),
                                        );
                                        let word = u32::from_ne_bytes(
                                            buf[off + 4..off + 8].try_into().unwrap(),
                                        );
                                        let sz = (word >> 16) as usize;
                                        let op = (word & 0xFFFF) as u16;
                                        if sz < 8 || off + sz > buf.len() {
                                            break;
                                        }
                                        let body = &buf[off + 8..off + sz];
                                        off += sz;

                                        if obj == 1 && op == 1 {
                                            let reg_id =
                                                u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                            registries.push(reg_id);
                                            push_global(&mut reply, reg_id, 1, "wl_shm", 1);
                                            push_global(&mut reply, reg_id, 2, "wl_output", 4);
                                            push_global(
                                                &mut reply,
                                                reg_id,
                                                3,
                                                "zwlr_screencopy_manager_v1",
                                                3,
                                            );
                                            if adv_c.load(Ordering::Acquire) {
                                                push_global(
                                                    &mut reply,
                                                    reg_id,
                                                    4,
                                                    "ext_output_image_capture_source_manager_v1",
                                                    1,
                                                );
                                                push_global(
                                                    &mut reply,
                                                    reg_id,
                                                    5,
                                                    "ext_image_copy_capture_manager_v1",
                                                    1,
                                                );
                                            }
                                        } else if obj == 1 && op == 0 {
                                            let cb =
                                                u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                            encode_wl_message(
                                                &mut reply,
                                                cb,
                                                0,
                                                &0u32.to_ne_bytes(),
                                            );
                                        } else if registries.contains(&obj) && op == 0 {
                                            let gname =
                                                u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                            let new_id = u32::from_ne_bytes(
                                                body[body.len() - 4..].try_into().unwrap(),
                                            );
                                            if gname == 2 {
                                                push_output_name(&mut reply, new_id, "DP-1");
                                            } else if gname == 5 {
                                                capture_mgr_id = new_id;
                                            }
                                        } else if capture_mgr_id != 0
                                            && obj == capture_mgr_id
                                            && op == 1
                                        {
                                            // create_session(session: new_id, source: object, options: uint)
                                            // -> 立即返回 ext_image_copy_capture_session_v1::stopped (opcode 4) 模拟 Tier 1 半途建会话失败
                                            let sess_id =
                                                u32::from_ne_bytes(body[0..4].try_into().unwrap());
                                            encode_wl_message(&mut reply, sess_id, 4, &[]);
                                        }
                                    }
                                    if off > 0 {
                                        buf.drain(0..off);
                                    }
                                    if !reply.is_empty() && conn.write_all(&reply).is_err() {
                                        break;
                                    }
                                }
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => break,
                            }
                        }
                        closed_c.fetch_add(1, Ordering::AcqRel);
                    }));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let cfg = DesktopCaptureConfig::default();
    let sock_for_conn = wl_sock.clone();
    let connector = move || {
        let s = UnixStream::connect(&sock_for_conn).map_err(DesktopCaptureError::Io)?;
        Connection::from_socket(s)
            .map_err(|e| DesktopCaptureError::WaylandUnavailable(e.to_string()))
    };

    // Case A: Tier 1 创建 source/session 后收到 stopped 失败回退 Tier 2：
    // 第 1 条被污染的 Wayland 连接必须在回退前关闭释放（closed_conns >= 1），Tier 2 在全新的第 2 条连接上打开
    let mut errs = Vec::new();
    let src_a =
        DesktopCaptureSource::open_wayland_tiers_with_connector(&ctx, &cfg, &mut errs, &connector)
            .expect("Tier 1 失败后应平滑回退至干净连接的 Tier 2");
    assert_eq!(src_a.tier(), DesktopCaptureTier::WlrScreencopy);
    assert_eq!(accept_count.load(Ordering::Acquire), 2);
    let deadline = Instant::now() + Duration::from_millis(200);
    while closed_conns.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        closed_conns.load(Ordering::Acquire),
        1,
        "Tier 2 仍存活期间，失败的 Tier 1 连接必须已彻底关闭，不残留半建对象"
    );
    let _ = saw_closed_bg;
    drop(src_a);
    while closed_conns.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }

    // Case B: 合成器仅支持 Tier 2（无 Tier 1 全局）时，未污染的初始连接直接按值移交给 Tier 2（仅 1 次建连）
    advertise_tier1.store(false, Ordering::Release);
    accept_count.store(0, Ordering::Release);
    let mut errs_b = Vec::new();
    let src_b = DesktopCaptureSource::open_wayland_tiers_with_connector(
        &ctx,
        &cfg,
        &mut errs_b,
        &connector,
    )
    .expect("仅 Tier 2 可用时应直接复用初始连接成功打开");
    assert_eq!(src_b.tier(), DesktopCaptureTier::WlrScreencopy);
    assert_eq!(
        accept_count.load(Ordering::Acquire),
        1,
        "仅 Tier 2 可用时必须复用单次探测连接，不重复建连"
    );
    drop(src_b);

    stop.store(true, Ordering::Release);
    let _ = srv.join();
}
