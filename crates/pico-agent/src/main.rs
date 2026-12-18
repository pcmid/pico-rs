use pico_agent::runtime::{AgentRuntimeConfig, start_agent_runtime};
use pico_ipc::IpcError;
use pico_ipc::runtime_dir::{RuntimePaths, SingleInstanceLock};

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    pico_agent::init_logging();

    let paths = RuntimePaths::from_env()?;
    paths.ensure_secure_dir()?;

    let _instance_lock = match SingleInstanceLock::acquire(&paths.agent_lock()) {
        Ok(lock) => lock,
        Err(IpcError::AlreadyLocked { path }) => {
            tracing::warn!(
                ?path,
                "pico-agent is already running; exiting duplicate instance"
            );
            return Ok(());
        }
        Err(err) => return Err(Box::new(err)),
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let run_res = rt.block_on(async move {
        let mut cfg = AgentRuntimeConfig::production(paths.clone());
        cfg.openxr_state_paths = RuntimePaths::state_for_runtime_env();
        cfg.async_capability_probe = true;
        let mut handle = start_agent_runtime(cfg).await?;
        tracing::info!(
            runtime_dir = %handle.runtime_paths.base_dir().display(),
            openxr_state_socket = ?handle.openxr_state_socket,
            service_id = %handle.service_id,
            main_tcp = %handle.main_tcp_addr,
            manual_probe = %handle.manual_probe_addr,
            advertise_ip = %handle.advertise_ipv4,
            revision = handle.state_rx.borrow().revision,
            "pico-agent v2 background daemon started"
        );

        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received SIGINT; shutting down pico-agent");
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM; shutting down pico-agent");
            }
            _ = handle.wait_stopped() => {
                tracing::info!("received control-plane or tray shutdown request; pico-agent cleanup complete");
            }
        }

        handle.shutdown().await;
        tracing::info!("pico-agent exited cleanly");
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    });

    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    drop(_instance_lock);
    run_res
}
