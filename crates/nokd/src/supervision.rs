//! Containers across nokd restarts (WBS 2.11, ADR-007).
//!
//! nokd is a child subreaper: a container's init becomes its child once the
//! helper exits. When nokd dies, the containers go to nok-init and keep
//! running. At start, nokd finds the containers an earlier nokd left
//! ([`Runtime::recover`]) and watches the adopted ones through their pidfd;
//! their exit comes from nok-init's vault.

use std::os::fd::OwnedFd;

use nok_runtime::recover::Decision;
use nok_runtime::vault::VaultClient;
use nok_runtime::{Container, Recovery, Runtime, Status};

/// Descriptors the vault kept for a container, by key.
type Kept = Vec<(String, Vec<OwnedFd>)>;

/// Makes nokd the parent of the containers it starts (ADR-007).
pub fn become_subreaper() -> std::io::Result<()> {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
    Ok(())
}

/// The runtime of nokd. When `recover` is set, finds the containers an
/// earlier nokd left and watches the adopted ones until they end.
pub async fn start(vault: Option<VaultClient>, recover: bool) -> Runtime {
    let mut runtime = Runtime::system();
    if let Some(vault) = vault {
        runtime = runtime.with_vault(vault);
    }
    if !recover {
        return runtime;
    }
    let recovering = runtime.clone();
    let recovery = match tokio::task::spawn_blocking(move || recovering.recover()).await {
        Ok(Ok(recovery)) => recovery,
        Ok(Err(e)) => {
            tracing::error!("supervision: recovery failed: {e}");
            return runtime;
        }
        Err(e) => {
            tracing::error!("supervision: recovery failed: {e}");
            return runtime;
        }
    };
    for (container, kept) in report(recovery) {
        tokio::spawn(watch(runtime.clone(), container, kept));
    }
    runtime
}

/// Logs what recovery found; returns the adopted containers.
fn report(recovery: Recovery) -> Vec<(Container, Kept)> {
    let found = recovery.containers.len();
    let mut adopted = Vec::new();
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
                adopted.push((container, recovered.kept));
            }
            (Decision::Ended(_), Some(exit)) => {
                ended += 1;
                tracing::info!("container {id}: ended while nokd was down, {exit}");
            }
            (_, Some(exit)) => tracing::info!("container {id}: stopped earlier, {exit}"),
            (decision, None) => tracing::warn!("container {id}: {decision:?} without an exit"),
        }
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
        "supervision: {found} containers found, {} adopted, {ended} ended while nokd was down",
        adopted.len()
    );
    adopted
}

/// Waits for an adopted container to end and records its exit.
///
/// [`Runtime::wait`] polls the pidfd in a blocking thread, one per adopted
/// container. Registering the pidfd with tokio (`AsyncFd`) would need
/// `unsafe` since tokio 1.54; one thread polling all pidfds can replace this
/// when nokd starts its own containers (WBS 2.13).
async fn watch(runtime: Runtime, mut container: Container, kept: Kept) {
    let id = container.id().to_owned();
    let waited = tokio::task::spawn_blocking(move || runtime.wait(&mut container)).await;
    match waited {
        Ok(Ok(exit)) => tracing::info!("container {id}: ended, {exit}"),
        Ok(Err(e)) => tracing::error!("container {id}: {e}"),
        Err(e) => tracing::error!("container {id}: {e}"),
    }
    // The output pipes are read from WBS 2.12 on.
    drop(kept);
}
