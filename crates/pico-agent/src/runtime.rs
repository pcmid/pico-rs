mod config;
mod control_and_shutdown;
mod event_loop;
mod startup;

const LOG_TARGET: &str = module_path!();

pub use self::config::{
    AgentRuntimeConfig, AgentRuntimeHandle, DEFAULT_CLIPBOARD_POLL_INTERVAL, RuntimeControlCommand,
};
pub use self::startup::start_agent_runtime;

#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::time::{Duration, Instant};

#[cfg(test)]
use pico_ipc::control::HostCapabilities;
#[cfg(test)]
use pico_ipc::runtime_dir::RuntimePaths;
#[cfg(test)]
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
use self::control_and_shutdown::graceful_shutdown_core_transport;
#[cfg(test)]
use crate::daemon_core::DaemonCore;

#[cfg(test)]
mod tests;
