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

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use nok_runtime::log::{Event, LogFile, Output, Rotation};
use nok_runtime::recover::Decision;
use nok_runtime::vault::VaultClient;
use nok_runtime::{Container, Recovery, Runtime, Status};

use crate::containers::record::{self, Record, Records};

/// A running copy's writer. Only the copying thread keeps it alive.
#[derive(Debug)]
pub struct LogHandle(Weak<Mutex<LogFile>>);

impl LogHandle {
    /// Serializes reopening with writing a whole chunk, even while the
    /// copy thread waits for input. No pipe is consumed by this call.
    pub fn reopen(&self) -> io::Result<()> {
        let log = self.0.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
        log.lock()
            .map_err(|_| io::Error::other("log writer lock poisoned"))?
            .reopen()
    }
}

/// A recovered container with its management record and live log writer.
#[derive(Debug)]
pub struct Recovered {
    pub container: Container,
    pub record: Option<Record>,
    pub cri: bool,
    pub log: Option<LogHandle>,
}

/// Makes nokd the parent of the containers it starts (ADR-007).
pub fn become_subreaper() -> std::io::Result<()> {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
    Ok(())
}

/// The runtime of nokd. When `recover` is set, also the containers an
/// earlier nokd left: adopted ones that still run or wait to start, and
/// ended ones with their exit.
pub async fn start(vault: Option<VaultClient>, recover: bool) -> (Runtime, Vec<Recovered>) {
    let mut runtime = Runtime::system();
    if let Some(vault) = vault {
        runtime = runtime.with_vault(vault);
    }
    if !recover {
        return (runtime, Vec::new());
    }
    let recovering = runtime.clone();
    let containers =
        match tokio::task::spawn_blocking(move || recovering.recover().map(report)).await {
            Ok(Ok(containers)) => containers,
            Ok(Err(e)) => {
                tracing::error!("supervision: recovery failed: {e}");
                return (runtime, Vec::new());
            }
            Err(e) => {
                tracing::error!("supervision: recovery failed: {e}");
                return (runtime, Vec::new());
            }
        };
    (runtime, containers)
}

/// Logs what recovery found and resumes copying the recovered outputs.
fn report(recovery: Recovery) -> Vec<Recovered> {
    let found = recovery.containers.len();
    let mut containers = Vec::new();
    let records = Records::new(record::DIR);
    let mut adopted = 0;
    let mut ended = 0;
    for recovered in recovery.containers {
        let container = recovered.container;
        let id = container.id().to_owned();
        for (key, fds) in &recovered.kept {
            tracing::info!("container {id}: got back {key} ({} descriptors)", fds.len());
        }
        let record = records.read(&id);
        let cri = record.is_none() && is_cri(&id);
        let output = Output::recovered(&container, recovered.kept);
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
        containers.push((
            Recovered {
                container,
                record,
                cri,
                log: None,
            },
            output,
        ));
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
    // Announce the recovered states before the copies resume, as on the
    // original recovery path. Each handle is ready before the node starts.
    containers
        .into_iter()
        .map(|(mut found, output)| {
            if let Some(path) = found.container.log_path()
                && let Some(output) = output
            {
                let id = found.container.id();
                match start_copy(id, path, output, found.cri) {
                    Ok(handle) => found.log = handle,
                    Err(e) => {
                        // The vault keeps the pipes open for the next nokd.
                        tracing::error!(
                            "container {id}: cannot open its log {}: {e}",
                            path.display()
                        );
                    }
                }
            }
            found
        })
        .collect()
}

/// Whether a container found after a restart is kubelet's: nok-cri wrote
/// its record before creating it.
fn is_cri(id: &str) -> bool {
    use nok_cri::containers::record::{FILE, PENDING, ROOT};
    let dir = Path::new(ROOT).join(id);
    dir.join(FILE).is_file() || dir.join(PENDING).is_file()
}

/// Opens the writer before publishing its handle and starts the single
/// copying thread. Kubelet rotates CRI logs, and nokd rotates debug logs.
pub fn start_copy(
    id: &str,
    path: &Path,
    output: Output,
    cri: bool,
) -> io::Result<Option<LogHandle>> {
    let rotation = if cri {
        Rotation::None
    } else {
        Rotation::default()
    };
    let file = match LogFile::open(path, rotation) {
        Ok(file) => file,
        // Preserve the debug container behavior: keep its pipes in the
        // vault, so the next nokd can retry when the log cannot be opened.
        Err(e) if !cri => {
            tracing::error!(
                "container {id}: cannot open its log {}: {e}",
                path.display()
            );
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let log = Arc::new(Mutex::new(file));
    let handle = LogHandle(Arc::downgrade(&log));
    tracing::info!("container {id}: output to {}", path.display());
    let id = id.to_owned();
    std::thread::Builder::new()
        .name(format!("log-{id}"))
        .spawn(move || copy_output(&id, output, log))?;
    Ok(Some(handle))
}

fn copy_output(id: &str, output: Output, log: Arc<Mutex<LogFile>>) {
    let copied = output.copy_with(
        |stream, time, chunk| {
            log.lock()
                .map_err(|_| io::Error::other("log writer lock poisoned"))?
                .write(stream, time, chunk)
        },
        |event| match event {
            Event::Failing(e) => {
                tracing::warn!("container {id}: cannot write its log, dropping output: {e}");
            }
            Event::Recovered { dropped } => {
                tracing::warn!("container {id}: writing its log again, {dropped} bytes dropped");
            }
        },
    );
    drop(log);
    match copied {
        Ok(copied) => tracing::info!(
            "container {id}: output ended, {} bytes logged, {} dropped",
            copied.bytes,
            copied.dropped
        ),
        Err(e) => tracing::error!("container {id}: copying its output: {e}"),
    }
}

#[cfg(test)]
#[path = "supervision_tests.rs"]
mod tests;
