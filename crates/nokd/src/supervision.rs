//! Containers across nokd restarts (WBS 2.11, ADR-007).
//!
//! nokd is a child subreaper: a container's init becomes its child once the
//! helper exits. When nokd dies, the containers go to nok-init and keep
//! running. At start, nokd finds the containers an earlier nokd left
//! ([`Runtime::recover`]); the containers of the node
//! (`crate::containers::node`) watch the adopted ones through their pidfd,
//! and their exit comes from nok-init's vault. Their output pipes, kept in
//! the vault, are copied on into the same log files (WBS 2.12), also those of
//! containers that ended while nokd was down: their pipes still hold output.

use std::path::{Path, PathBuf};

use nok_runtime::log::{Event, LogFile, Output, Rotation};
use nok_runtime::recover::Decision;
use nok_runtime::vault::VaultClient;
use nok_runtime::{Container, Recovery, Runtime, Status};

/// A container's output to copy into its log.
type Copy = (String, PathBuf, Output);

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
    let (containers, copies) = report(recovery);
    for (id, path, output) in copies {
        tokio::task::spawn_blocking(move || copy_output(&id, &path, output));
    }
    (runtime, containers)
}

/// Logs what recovery found; returns the containers and the outputs to copy
/// on.
fn report(recovery: Recovery) -> (Vec<Container>, Vec<Copy>) {
    let found = recovery.containers.len();
    let mut containers = Vec::new();
    let mut copies = Vec::new();
    let mut adopted = 0;
    let mut ended = 0;
    for recovered in recovery.containers {
        let container = recovered.container;
        let id = container.id().to_owned();
        for (key, fds) in &recovered.kept {
            tracing::info!("container {id}: got back {key} ({} descriptors)", fds.len());
        }
        if let Some(path) = container.log_path().map(Path::to_owned)
            && let Some(output) = Output::recovered(&container, recovered.kept)
        {
            copies.push((id.clone(), path, output));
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
    (containers, copies)
}

/// Copies a container's output into its log at `path` until the container
/// and everything that got its output have exited. Blocks.
pub fn copy_output(id: &str, path: &Path, output: Output) {
    let mut log = match LogFile::open(path, Rotation::default()) {
        Ok(log) => log,
        Err(e) => {
            // The pipes stay in the vault: the container blocks once they
            // are full, and the next nokd tries again.
            tracing::error!(
                "container {id}: cannot open its log {}: {e}",
                path.display()
            );
            return;
        }
    };
    tracing::info!("container {id}: output to {}", path.display());
    let copied = output.copy(&mut log, |event| match event {
        Event::Failing(e) => {
            tracing::warn!("container {id}: cannot write its log, dropping output: {e}");
        }
        Event::Recovered { dropped } => {
            tracing::warn!("container {id}: writing its log again, {dropped} bytes dropped");
        }
    });
    match copied {
        Ok(copied) => tracing::info!(
            "container {id}: output ended, {} bytes logged, {} dropped",
            copied.bytes,
            copied.dropped
        ),
        Err(e) => tracing::error!("container {id}: copying its output: {e}"),
    }
}
