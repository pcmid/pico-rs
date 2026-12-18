use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use pico_protocol::discovery::{
    MAX_MANUAL_PROBE_BYTES, MDNS_SERVICE_TYPE, ManualIpProbe, MdnsServiceInstance,
    UDP_DISCOVERY_PORT, decode_udp_discovery, encode_udp_discovery,
};
use rand::Rng;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoverySource {
    UdpBroadcast,
    Mdns,
    ManualIpProbe,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryEvent {
    HeadsetDiscovered {
        service_id: String,
        peer_ip: IpAddr,
        tcp_port: u16,
        source: DiscoverySource,
    },
    ManualProbeReceived {
        remote_service_id: String,
        peer_ip: IpAddr,
        headset_tcp_port: u16,
    },
}

/// 使用 `rand` 生成 12 字节合法 ASCII `service_id`（形如 `xre_XXXXXXXX`，与 S00 实证 61 字节 UDP 广播定长对齐）。
pub fn generate_local_service_id() -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut rng = rand::rng();
    let mut id = String::with_capacity(12);
    id.push_str("xre_");
    for _ in 0..8 {
        let idx = rng.random_range(0..ALPHABET.len());
        id.push(ALPHABET[idx] as char);
    }
    id
}

/// 探测本机活跃的非回环局域网 IPv4 地址（优先 RFC1918 私有局域网段，其次任意非回环 IPv4，兜底 `127.0.0.1`）。
pub fn detect_local_lan_ipv4() -> Ipv4Addr {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `ifap` 为栈上有效输出指针，成功时结束前必调用 `freeifaddrs`。
    if unsafe { libc::getifaddrs(&raw mut ifap) } != 0 || ifap.is_null() {
        return Ipv4Addr::LOCALHOST;
    }

    let mut private_candidate: Option<Ipv4Addr> = None;
    let mut any_non_loopback: Option<Ipv4Addr> = None;

    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: 遍历内核/glibc 构造的 `ifaddrs` 链表。
        let ifa = unsafe { &*cur };
        let is_up = (ifa.ifa_flags & (libc::IFF_UP as u32)) != 0;
        let is_loopback = (ifa.ifa_flags & (libc::IFF_LOOPBACK as u32)) != 0;
        if is_up && !is_loopback && !ifa.ifa_addr.is_null() {
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if family == libc::AF_INET {
                let sin = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                    if is_rfc1918_private(ip) && private_candidate.is_none() {
                        private_candidate = Some(ip);
                    } else if any_non_loopback.is_none() {
                        any_non_loopback = Some(ip);
                    }
                }
            }
        }
        cur = ifa.ifa_next;
    }

    // SAFETY: 释放由 `getifaddrs` 分配的链表。
    unsafe {
        libc::freeifaddrs(ifap);
    }

    private_candidate
        .or(any_non_loopback)
        .unwrap_or(Ipv4Addr::LOCALHOST)
}

fn is_rfc1918_private(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b))
}

pub fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` 指向有效可写数组，长度留 1 字节保证 NUL 结尾。
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len() - 1) };
    if rc == 0
        && let Ok(cstr) = CStr::from_bytes_until_nul(&buf)
        && let Ok(name) = cstr.to_str()
    {
        let cleaned = name.trim().trim_end_matches(".local");
        if !cleaned.is_empty() {
            return cleaned.to_owned();
        }
    }
    "pico-host".to_owned()
}

// =============================================================================
// 1. UDP 61537 局域网广播发现（使用 `socket2` 设置复用与广播选项）
// =============================================================================

#[derive(Clone, Debug)]
pub struct UdpDiscoveryConfig {
    pub bind_addr: SocketAddr,
    pub broadcast_target: SocketAddr,
    pub broadcast_interval: Duration,
    pub local_service_id: String,
    pub main_tcp_port: u16,
}

impl UdpDiscoveryConfig {
    pub fn default_lan(local_service_id: String, main_tcp_port: u16) -> Self {
        Self {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], UDP_DISCOVERY_PORT)),
            broadcast_target: SocketAddr::from(([255, 255, 255, 255], UDP_DISCOVERY_PORT)),
            broadcast_interval: Duration::from_millis(500),
            local_service_id,
            main_tcp_port,
        }
    }
}

pub async fn spawn_udp_discovery(
    cfg: UdpDiscoveryConfig,
    event_tx: mpsc::Sender<DiscoveryEvent>,
) -> Result<(SocketAddr, JoinHandle<()>), std::io::Error> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = socket.set_reuse_port(true);
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&cfg.bind_addr.into())?;

    let std_sock: std::net::UdpSocket = socket.into();
    let sock = UdpSocket::from_std(std_sock)?;
    let local_addr = sock.local_addr()?;

    let handle = tokio::spawn(async move {
        let Ok(payload) = encode_udp_discovery(&cfg.local_service_id, cfg.main_tcp_port) else {
            tracing::warn!("failed to build UDP 61537 broadcast discovery packet");
            return;
        };
        let mut ticker = tokio::time::interval(cfg.broadcast_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut recv_buf = [0u8; 2048];

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let _ = sock.send_to(&payload, cfg.broadcast_target).await;
                }
                recv_res = sock.recv_from(&mut recv_buf) => {
                    match recv_res {
                        Ok((n, src)) => {
                            if let Ok(pkt) = decode_udp_discovery(&recv_buf[..n])
                                && pkt.service_id != cfg.local_service_id
                            {
                                let _ = event_tx.try_send(DiscoveryEvent::HeadsetDiscovered {
                                    service_id: pkt.service_id,
                                    peer_ip: src.ip(),
                                    tcp_port: pkt.tcp_port,
                                    source: DiscoverySource::UdpBroadcast,
                                });
                            }
                        }
                        Err(err) => {
                            tracing::debug!(?err, "UDP discovery socket read error");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        }
    });

    Ok((local_addr, handle))
}

// =============================================================================
// 2. 基于 `mdns-sd` 的 `_picoxrss2._tcp.local.` 服务注册与发现浏览
// =============================================================================

#[derive(Clone, Debug)]
pub struct MdnsDiscoveryConfig {
    pub local_service_id: String,
    pub host_label: String,
    pub advertise_ipv4: Ipv4Addr,
    pub main_tcp_port: u16,
}

impl MdnsDiscoveryConfig {
    pub fn default_lan(
        local_service_id: String,
        advertise_ipv4: Ipv4Addr,
        main_tcp_port: u16,
    ) -> Self {
        Self {
            local_service_id,
            host_label: local_hostname(),
            advertise_ipv4,
            main_tcp_port,
        }
    }
}

/// 构造供 `mdns-sd` 注册的 `_picoxrss2._tcp.local.` 服务描述（仅基于标准 DNS-SD 实例名与 SRV 端口，不附带未实测 TXT 必填键）。
pub fn build_mdns_service_info(cfg: &MdnsDiscoveryConfig) -> Result<ServiceInfo, String> {
    let clean_host: String = cfg
        .host_label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let host_fqdn = format!(
        "{}.local.",
        if clean_host.is_empty() {
            "pico-host"
        } else {
            &clean_host
        }
    );
    ServiceInfo::new(
        MDNS_SERVICE_TYPE,
        &cfg.local_service_id,
        &host_fqdn,
        IpAddr::V4(cfg.advertise_ipv4),
        cfg.main_tcp_port,
        None,
    )
    .map_err(|err| format!("failed to construct mDNS ServiceInfo: {err}"))
}

/// 解析 `mdns-sd` 浏览返回的已解析服务，经 `MdnsServiceInstance::from_dns_sd` 校验后提取发现事件。
pub fn convert_mdns_resolved(
    fullname: &str,
    port: u16,
    addresses: &[IpAddr],
    local_service_id: &str,
) -> Option<DiscoveryEvent> {
    let inst = MdnsServiceInstance::from_dns_sd(fullname, port, Some(local_service_id)).ok()?;
    let peer_ip = addresses
        .iter()
        .copied()
        .find(IpAddr::is_ipv4)
        .or_else(|| addresses.first().copied())?;
    Some(DiscoveryEvent::HeadsetDiscovered {
        service_id: inst.service_id,
        peer_ip,
        tcp_port: inst.srv_port,
        source: DiscoverySource::Mdns,
    })
}

pub struct MdnsServiceHandle {
    daemon: ServiceDaemon,
    browse_task: JoinHandle<()>,
}

impl MdnsServiceHandle {
    pub fn shutdown(self) {
        self.browse_task.abort();
        let _ = self.daemon.shutdown();
    }
}

/// 启动基于 `mdns-sd` 的 `_picoxrss2._tcp.local.` 注册与浏览服务；多播不可用时返回错误由调用方优雅降级。
pub fn spawn_mdns_discovery(
    cfg: MdnsDiscoveryConfig,
    event_tx: mpsc::Sender<DiscoveryEvent>,
) -> Result<MdnsServiceHandle, String> {
    let daemon =
        ServiceDaemon::new().map_err(|e| format!("failed to initialize mdns-sd daemon: {e}"))?;
    let service_info = build_mdns_service_info(&cfg)?;
    daemon
        .register(service_info)
        .map_err(|e| format!("failed to register _picoxrss2._tcp.local. service: {e}"))?;
    let receiver = daemon
        .browse(MDNS_SERVICE_TYPE)
        .map_err(|e| format!("failed to browse _picoxrss2._tcp.local. service: {e}"))?;

    let local_id = cfg.local_service_id;
    let browse_task = tokio::spawn(async move {
        while let Ok(event) = receiver.recv_async().await {
            if let ServiceEvent::ServiceResolved(resolved) = event {
                let addrs: Vec<IpAddr> = resolved
                    .addresses
                    .iter()
                    .map(|scoped| scoped.to_ip_addr())
                    .collect();
                if let Some(disc_ev) =
                    convert_mdns_resolved(&resolved.fullname, resolved.port, &addrs, &local_id)
                {
                    let _ = event_tx.try_send(disc_ev);
                }
            }
        }
    });

    Ok(MdnsServiceHandle {
        daemon,
        browse_task,
    })
}

// =============================================================================
// 3. 19 字节手动 IP 探测短连接监听服务 (`manual_server`)
// =============================================================================

pub async fn spawn_manual_probe_server(
    bind_addr: SocketAddr,
    local_service_id: String,
    event_tx: mpsc::Sender<DiscoveryEvent>,
) -> Result<(SocketAddr, JoinHandle<()>), std::io::Error> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, peer_addr)) = listener.accept().await else {
                break;
            };
            let local_id = local_service_id.clone();
            let tx = event_tx.clone();
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(64);
                let mut tmp = [0u8; 64];
                let read_res = tokio::time::timeout(Duration::from_secs(2), async {
                    while buf.len() < MAX_MANUAL_PROBE_BYTES {
                        let n = stream.read(&mut tmp).await?;
                        if n == 0 {
                            break;
                        }
                        let take = n.min(MAX_MANUAL_PROBE_BYTES - buf.len());
                        buf.extend_from_slice(&tmp[..take]);
                        if buf.contains(&b'\n') {
                            break;
                        }
                    }
                    Ok::<(), std::io::Error>(())
                })
                .await;

                // 严格按阶段 1 实证：不回写任何应用层字节，读取后立即关闭短连接
                drop(stream);

                if read_res.is_err() {
                    return;
                }
                match ManualIpProbe::decode(&buf, Some(&local_id)) {
                    Ok(probe) => {
                        let _ = tx
                            .send(DiscoveryEvent::ManualProbeReceived {
                                remote_service_id: probe.remote_service_id,
                                peer_ip: peer_addr.ip(),
                                headset_tcp_port: probe.headset_tcp_port,
                            })
                            .await;
                    }
                    Err(err) => {
                        tracing::debug!(
                            peer = %peer_addr,
                            ?err,
                            raw_len = buf.len(),
                            "ignoring invalid manual IP probe packet"
                        );
                    }
                }
            });
        }
    });

    Ok((local_addr, handle))
}

/// 构造测试或默认回环地址的便捷工具。
pub const fn loopback_ephemeral() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
}
