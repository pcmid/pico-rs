use bytes::Bytes;
use prost::Message;

use crate::error::ProtocolError;
use crate::messages::BroadcastMessage;

pub const UDP_DISCOVERY_PORT: u16 = 61537;
pub const DISCOVERY_BROADCAST_PASSWORD: &str = "PicoStreamingServiceDiscoveryBroadcast000";
pub const MDNS_SERVICE_TYPE: &str = "_picoxrss2._tcp.local.";
const MDNS_SERVICE_SUFFIX_NO_DOT: &str = "._picoxrss2._tcp.local";
pub const MAX_MANUAL_PROBE_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UdpDiscoveryPacket {
    pub service_id: String,
    pub tcp_port: u16,
}

pub fn encode_udp_discovery(service_id: &str, tcp_port: u16) -> Result<Bytes, ProtocolError> {
    if !is_valid_ascii_service_id(service_id) {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "service_id must be a non-empty visible ASCII string without whitespace",
        ));
    }
    if tcp_port == 0 {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "tcp_port must be within 1..=65535",
        ));
    }
    let msg = BroadcastMessage {
        password: DISCOVERY_BROADCAST_PASSWORD.to_owned(),
        id: service_id.to_owned(),
        port: u32::from(tcp_port),
    };
    Ok(Bytes::from(msg.encode_to_vec()))
}

pub fn decode_udp_discovery(raw: &[u8]) -> Result<UdpDiscoveryPacket, ProtocolError> {
    let msg = BroadcastMessage::decode(raw)?;
    if msg.password != DISCOVERY_BROADCAST_PASSWORD {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "broadcast verification secret mismatch",
        ));
    }
    if !is_valid_ascii_service_id(&msg.id) {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "invalid service_id in broadcast packet",
        ));
    }
    let tcp_port = u16::try_from(msg.port).map_err(|_| {
        ProtocolError::InvalidDiscoveryPacket("port in broadcast packet out of 1..=65535")
    })?;
    if tcp_port == 0 {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "port in broadcast packet must not be 0",
        ));
    }
    Ok(UdpDiscoveryPacket {
        service_id: msg.id,
        tcp_port,
    })
}

/// 基于标准 DNS-SD 实例名 `<service_id>._picoxrss2._tcp.local.` 与 `SRV` 端口的服务通告信息（不对未实测 TXT 键做必填假设）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdnsServiceInstance {
    pub service_id: String,
    pub srv_port: u16,
}

impl MdnsServiceInstance {
    pub fn new(service_id: impl Into<String>, srv_port: u16) -> Result<Self, ProtocolError> {
        let service_id = service_id.into();
        if !is_valid_mdns_instance_label(&service_id) {
            return Err(ProtocolError::InvalidDiscoveryPacket(
                "mDNS instance service_id must be a non-empty visible ASCII string without dots or whitespace",
            ));
        }
        if srv_port == 0 {
            return Err(ProtocolError::InvalidDiscoveryPacket(
                "mDNS SRV port must be within 1..=65535",
            ));
        }
        Ok(Self {
            service_id,
            srv_port,
        })
    }

    pub fn full_instance_name(&self) -> String {
        format!("{}.{}", self.service_id, MDNS_SERVICE_TYPE)
    }

    pub fn from_dns_sd(
        full_instance_name: &str,
        srv_port: u16,
        local_service_id: Option<&str>,
    ) -> Result<Self, ProtocolError> {
        let service_id = parse_mdns_instance_name(full_instance_name)?;
        if let Some(local_id) = local_service_id
            && !local_id.is_empty()
            && service_id == local_id
        {
            return Err(ProtocolError::InvalidDiscoveryPacket(
                "mDNS instance service_id matches local service_id",
            ));
        }
        Self::new(service_id, srv_port)
    }
}

/// 从标准 DNS-SD 服务实例全名 `<service_id>._picoxrss2._tcp.local[.]` 提取 `service_id`。
pub fn parse_mdns_instance_name(full_instance_name: &str) -> Result<String, ProtocolError> {
    let trimmed = full_instance_name
        .strip_suffix('.')
        .unwrap_or(full_instance_name);
    if trimmed.len() <= MDNS_SERVICE_SUFFIX_NO_DOT.len() {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "mDNS instance name too short or missing service suffix",
        ));
    }
    let split_at = trimmed.len() - MDNS_SERVICE_SUFFIX_NO_DOT.len();
    if !trimmed.is_char_boundary(split_at) {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "mDNS instance name suffix is not valid ASCII",
        ));
    }
    let (instance_id, suffix) = trimmed.split_at(split_at);
    if !suffix.eq_ignore_ascii_case(MDNS_SERVICE_SUFFIX_NO_DOT) {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "mDNS service type mismatch (expected _picoxrss2._tcp.local.)",
        ));
    }
    if !is_valid_mdns_instance_label(instance_id) {
        return Err(ProtocolError::InvalidDiscoveryPacket(
            "invalid service_id in mDNS instance name",
        ));
    }
    Ok(instance_id.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualIpProbe {
    pub remote_service_id: String,
    pub headset_tcp_port: u16,
}

impl ManualIpProbe {
    pub fn new(
        remote_service_id: impl Into<String>,
        headset_tcp_port: u16,
    ) -> Result<Self, ProtocolError> {
        let remote_service_id = remote_service_id.into();
        if !is_valid_ascii_service_id(&remote_service_id) {
            return Err(ProtocolError::InvalidManualProbe(
                "remote_service_id must be a non-empty visible ASCII string without whitespace",
            ));
        }
        if headset_tcp_port == 0 {
            return Err(ProtocolError::InvalidManualProbe(
                "headset_tcp_port must be within 1..=65535",
            ));
        }
        Ok(Self {
            remote_service_id,
            headset_tcp_port,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        format!("{} {}\n", self.remote_service_id, self.headset_tcp_port).into_bytes()
    }

    pub fn decode(raw: &[u8], local_service_id: Option<&str>) -> Result<Self, ProtocolError> {
        if raw.is_empty() {
            return Err(ProtocolError::InvalidManualProbe(
                "manual probe connection sent no data",
            ));
        }
        if raw.len() > MAX_MANUAL_PROBE_BYTES {
            return Err(ProtocolError::InvalidManualProbe(
                "manual probe packet exceeds 256-byte limit",
            ));
        }
        let text = std::str::from_utf8(raw).map_err(|_| {
            ProtocolError::InvalidManualProbe("manual probe packet is not valid ASCII/UTF-8")
        })?;
        let without_lf = text
            .strip_suffix('\n')
            .ok_or(ProtocolError::InvalidManualProbe(
                "manual probe packet must end with 0x0A newline",
            ))?;
        let line = without_lf.strip_suffix('\r').unwrap_or(without_lf);
        if line.contains('\n') || line.contains('\r') {
            return Err(ProtocolError::InvalidManualProbe(
                "manual probe packet must be a single line",
            ));
        }

        let (remote_id, port_text) =
            line.split_once(' ')
                .ok_or(ProtocolError::InvalidManualProbe(
                    "manual probe packet missing space delimiter",
                ))?;
        if port_text.contains(' ') {
            return Err(ProtocolError::InvalidManualProbe(
                "manual probe packet contains extra space-delimited fields",
            ));
        }
        if !is_valid_ascii_service_id(remote_id) {
            return Err(ProtocolError::InvalidManualProbe(
                "invalid remote_service_id",
            ));
        }
        if let Some(local_id) = local_service_id
            && !local_id.is_empty()
            && remote_id == local_id
        {
            return Err(ProtocolError::InvalidManualProbe(
                "remote_service_id matches local service_id",
            ));
        }
        if port_text.is_empty() || !port_text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ProtocolError::InvalidManualProbe(
                "port field must be decimal digits",
            ));
        }
        let port: u16 = port_text
            .parse()
            .map_err(|_| ProtocolError::InvalidManualProbe("port value exceeds u16 range"))?;
        if port == 0 {
            return Err(ProtocolError::InvalidManualProbe("port must not be 0"));
        }

        Ok(Self {
            remote_service_id: remote_id.to_owned(),
            headset_tcp_port: port,
        })
    }
}

fn is_valid_ascii_service_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic())
}

fn is_valid_mdns_instance_label(s: &str) -> bool {
    is_valid_ascii_service_id(s) && !s.contains('.')
}
