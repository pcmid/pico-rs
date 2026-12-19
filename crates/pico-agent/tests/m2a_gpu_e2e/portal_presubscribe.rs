use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pico_agent::desktop_capture::{
    DesktopCaptureError, call_portal_request_with_presubscribe, portal_request_path_for_sender,
};

// =============================================================================
// 测试 8（P0-2 回归）：XDG Desktop Portal 预订阅 Request::Response 捕获得立即信号 + 超时保护
// =============================================================================

struct IsolatedDbusDaemon {
    child: Child,
    address: String,
}

impl IsolatedDbusDaemon {
    fn start(dir: &Path) -> Option<Self> {
        let sock_path = dir.join("isolated-portal-dbus.sock");
        let address = format!("unix:path={}", sock_path.display());
        let conf_path = dir.join("isolated-bus.conf");
        let conf = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{address}</listen>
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
        fs::write(&conf_path, conf).ok()?;
        let child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", conf_path.display()))
            .arg("--nofork")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let deadline = Instant::now() + Duration::from_secs(2);
        while !sock_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !sock_path.exists() {
            return None;
        }
        Some(Self { child, address })
    }
}

impl Drop for IsolatedDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct MockPortalScreenCast;

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl MockPortalScreenCast {
    /// 场景 A：方法返回前立即向预期 Request 路径发送 `Response` 信号（检验预订阅防漏信号）。
    async fn create_session(
        &self,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("缺少 sender".to_owned()))?;
        let token = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "default_tok".to_owned());
        let req_path = portal_request_path_for_sender(sender.as_str(), &token);
        let obj_path = zbus::zvariant::OwnedObjectPath::try_from(req_path.clone())
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        // 刻意在方法返回之前立刻发射 Response 信号，模拟 xdg-desktop-portal 无弹窗即刻响应的竞态
        let mut results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
        results.insert(
            "session_handle".to_owned(),
            zbus::zvariant::Value::from("/org/freedesktop/portal/desktop/session/mock/s1"),
        );
        conn.emit_signal(
            Some(sender.as_str()),
            req_path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        Ok(obj_path)
    }

    /// 场景 B：返回与预期不同的实际路径（兼容旧版 Portal），并在稍后发射信号。
    async fn select_sources(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("缺少 sender".to_owned()))?
            .to_owned();
        let alt_path = "/org/freedesktop/portal/desktop/request/legacy/alt_tok_99".to_owned();
        let obj_path = zbus::zvariant::OwnedObjectPath::try_from(alt_path.clone())
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let conn_cloned = conn.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let mut results: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
            results.insert("ok".to_owned(), zbus::zvariant::Value::from(true));
            let _ = conn_cloned
                .emit_signal(
                    Some(sender.as_str()),
                    alt_path.as_str(),
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(0u32, results),
                )
                .await;
        });
        Ok(obj_path)
    }

    /// 场景 C：返回 Request 路径后永不发送 Response 信号（检验严格超时绝不无限挂死）。
    async fn start(
        &self,
        options: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedObjectPath> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("缺少 sender".to_owned()))?;
        let token = options
            .get("handle_token")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .unwrap_or_else(|| "hang_tok".to_owned());
        let req_path = portal_request_path_for_sender(sender.as_str(), &token);
        zbus::zvariant::OwnedObjectPath::try_from(req_path)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_presubscribe_catches_immediate_response_and_enforces_timeout() {
    // 1) 验证预订阅对象路径生成规则
    assert_eq!(
        portal_request_path_for_sender(":1.42", "tok_1"),
        "/org/freedesktop/portal/desktop/request/1_42/tok_1"
    );
    assert_eq!(
        portal_request_path_for_sender("1.99.2", "abc"),
        "/org/freedesktop/portal/desktop/request/1_99_2/abc"
    );

    let tmp = tempfile::tempdir().unwrap();
    let Some(daemon) = IsolatedDbusDaemon::start(tmp.path()) else {
        eprintln!("[skip] 缺少 dbus-daemon，跳过隔离 D-Bus 预订阅竞态实测");
        return;
    };

    let server_conn = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at("/org/freedesktop/portal/desktop", MockPortalScreenCast)
        .unwrap()
        .build()
        .await
        .expect("连接私有 dbus-daemon 服务端失败");

    let client_conn = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .expect("连接私有 dbus-daemon 客户端失败");

    let sc = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )
    .await
    .unwrap();
    let unique = client_conn.unique_name().unwrap().as_str().to_owned();

    // 场景 A：服务端在方法返回前立即发射 Response 信号，预订阅必须无漏信号捕获
    let expected_a = portal_request_path_for_sender(&unique, "tok_immediate");
    let res_a = call_portal_request_with_presubscribe(
        &client_conn,
        Some("org.freedesktop.portal.Desktop"),
        &expected_a,
        Duration::from_secs(2),
        || async {
            let mut opts: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
            opts.insert("handle_token", zbus::zvariant::Value::from("tok_immediate"));
            sc.call("CreateSession", &(opts,))
                .await
                .map_err(|e| DesktopCaptureError::Portal(e.to_string()))
        },
    )
    .await
    .expect("预订阅应捕获方法返回前立即发射的 Response 信号");
    let sess = res_a
        .get("session_handle")
        .and_then(|v| v.downcast_ref::<String>().ok())
        .unwrap();
    assert_eq!(sess, "/org/freedesktop/portal/desktop/session/mock/s1");

    // 场景 B：服务端返回与预期不一致的实际 Request 路径，补订后成功收到 Response
    let expected_b = portal_request_path_for_sender(&unique, "tok_mismatch");
    let res_b = call_portal_request_with_presubscribe(
        &client_conn,
        Some("org.freedesktop.portal.Desktop"),
        &expected_b,
        Duration::from_secs(2),
        || async {
            sc.call("SelectSources", &())
                .await
                .map_err(|e| DesktopCaptureError::Portal(e.to_string()))
        },
    )
    .await
    .expect("路径不一致时补充订阅应成功接收 Response 信号");
    assert_eq!(
        res_b.get("ok").and_then(|v| v.downcast_ref::<bool>().ok()),
        Some(true)
    );

    // 场景 C：服务端永不发送 Response 信号，必须在超时阈值内确定性返回 Portal 错误而非挂死
    let expected_c = portal_request_path_for_sender(&unique, "tok_timeout");
    let t0 = Instant::now();
    let res_c = call_portal_request_with_presubscribe(
        &client_conn,
        Some("org.freedesktop.portal.Desktop"),
        &expected_c,
        Duration::from_millis(150),
        || async {
            let mut opts: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
            opts.insert("handle_token", zbus::zvariant::Value::from("tok_timeout"));
            sc.call("Start", &(opts,))
                .await
                .map_err(|e| DesktopCaptureError::Portal(e.to_string()))
        },
    )
    .await;
    let elapsed = t0.elapsed();
    assert!(
        matches!(res_c, Err(DesktopCaptureError::Portal(ref msg)) if msg.contains("timed out")),
        "无 Response 信号时应返回带超时提示的 DesktopCaptureError::Portal，实际={res_c:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(120) && elapsed < Duration::from_secs(2),
        "超时耗时异常: {elapsed:?}"
    );

    drop(client_conn);
    drop(server_conn);
    drop(daemon);
    eprintln!(
        "[p0_2_portal_presubscribe] immediate signal captured, alt-path fallback ok, timeout triggered in {elapsed:?}"
    );
}
