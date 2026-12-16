//! Containers across nokd restarts (WBS 2.11, ADR-007).
//!
//! nokd is a child subreaper: a container's init becomes its child once the
//! helper exits. When nokd dies, the containers go to nok-init and keep
//! running. At start, nokd finds the containers an earlier nokd left
//! ([`Runtime::recover`]); the containers of the node
//! (`crate::containers::node`) watch the adopted ones through their pidfd,
//! and their exit comes from nok-init's vault.

use nok_runtime::recover::Decision;
use nok_runtime::vault::VaultClient;
use nok_runtime::{Container, Recovery, Runtime, Status};

/// Makes nokd the parent of the containers it starts (ADR-007).
pub fn become_subreaper() -> std::io::Result<()> {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
    Ok(())
}

/// The runtime of nokd. When `recover` is set, also the containers an
/// earlier nokd left: adopted ones that still run or wait to start, and
/// ended ones with their exit.
pub async fn start(vault: Option<VaultClient>, recover: bool) -> (Runtime, Vec<Container>) {
    let mut runtime = Runtime::system();
    if let Some(vault) = vault {
        runtime = runtime.with_vault(vault);
    }
    if !recover {
        return (runtime, Vec::new());
    }
    let recovering = runtime.clone();
    let recovery = match tokio::task::spawn_blocking(move || recovering.recover()).await {
        Ok(Ok(recovery)) => recovery,
        Ok(Err(e)) => {
            tracing::error!("supervision: recovery failed: {e}");
            return (runtime, Vec::new());
        }
        Err(e) => {
            tracing::error!("supervision: recovery failed: {e}");
            return (runtime, Vec::new());
        }
    };
    (runtime, report(recovery))
}

/// Logs what recovery found; returns the containers. The descriptors the
/// vault kept are closed here; the vault keeps its own, and the output pipes
/// are read from WBS 2.12 on.
fn report(recovery: Recovery) -> Vec<Container> {
    let found = recovery.containers.len();
    let mut containers = Vec::new();
    let mut adopted = 0;
    let mut ended = 0;
    for recovered in recovery.containers {
        let container = recovered.container;
        let id = container.id().to_owned();
        for (key, fds) in &recovered.kept {
            tracing::info!("container {id}: got back {key} ({} descriptors)", fds.len());
        }
        match (recovered.decision, container.exit()) {
            (Decision::Adopt, _) => {
                let status = match container.state().status {
                    Status::Created => "created",
                    Status::Running => "running",
                    Status::Stopped => "stopped",
                };
                let pid = container.pid().as_raw_nonzero();
                tracing::info!("container {id}: adopted ({status}), pid {pid}");
                adopted += 1;
            }
            (Decision::Ended(_), Some(exit)) => {
                ended += 1;
                tracing::info!("container {id}: ended while nokd was down, {exit}");
            }
            (_, Some(exit)) => tracing::info!("container {id}: stopped earlier, {exit}"),
            (decision, None) => tracing::warn!("container {id}: {decision:?} without an exit"),
        }
        containers.push(container);
    }
    for broken in &recovery.broken {
        tracing::error!("supervision: {}: {}; left alone", broken.name, broken.error);
    }
    for (id, error) in &recovery.failed {
        tracing::error!("supervision: container {id}: {error}");
    }
    for what in &recovery.swept {
        tracing::info!("supervision: removed {what} (no state file)");
    }
    tracing::info!(
        "supervision: {found} containers found, {adopted} adopted, {ended} ended while nokd was down"
    );
    containers
}
