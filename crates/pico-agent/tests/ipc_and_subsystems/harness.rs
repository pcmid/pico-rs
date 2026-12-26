use std::fs;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use pico_agent::daemon_core::GuiLaunchSpec;
use pico_agent::runtime::AgentRuntimeConfig;
use pico_ipc::runtime_dir::RuntimePaths;

pub(crate) fn count_fds_matching(needle: &str) -> usize {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter(|entry| {
            fs::read_link(entry.path())
                .ok()
                .is_some_and(|target| target.to_string_lossy().contains(needle))
        })
        .count()
}

pub(crate) fn test_runtime_config(tmp: &tempfile::TempDir) -> AgentRuntimeConfig {
    let runtime_paths = RuntimePaths::from_dir(tmp.path().join("pico-rs"));
    let mut cfg = AgentRuntimeConfig::production(runtime_paths);
    cfg.config_file_path = Some(tmp.path().join("agent_config.json"));
    cfg.main_tcp_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.manual_probe_bind = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    cfg.enable_udp_discovery = false;
    cfg.enable_mdns_discovery = false;
    cfg.enable_ksni_tray = false;
    cfg.enable_host_input_capture = false;
    cfg.gui_launch_spec = GuiLaunchSpec::disabled();
    cfg.shm_name = format!("pico-subsys-{}", std::process::id());
    cfg
}
