//! Where the output of a debug container goes (issue #82 §4, WBS 2.12 #81):
//! two pipes kept in nok-init's vault, copied by a thread of their own into
//! a CRI log under `/var/log/pods` ([`nok_runtime::log::debug_log_path`]).
//! `ContainerLogs` reads that file with [`nok_runtime::log::Follow`].

use std::fs;
use std::path::{Path, PathBuf};

use nok_runtime::log::{self, Pipes};
use nok_runtime::{Container, Runtime, Stdio};

use super::ContainerError;

/// The log of debug container `id`.
pub fn path(id: &str) -> PathBuf {
    log::debug_log_path(id)
}

/// The pipes for a new container: give `Stdio` to `Runtime::create`, then
/// [`start`] the copy with `Pipes`.
pub fn pipes() -> Result<(Stdio, Pipes), ContainerError> {
    log::pipes().map_err(|e| ContainerError::Failed(format!("output pipes: {e}")))
}

/// Records the log in the container's state, keeps the reading ends in the
/// vault and copies them into the log in a thread, until every writer is
/// gone. Call it before `Runtime::start`.
pub fn start(
    runtime: &Runtime,
    container: &mut Container,
    pipes: Pipes,
) -> Result<(), ContainerError> {
    let path = path(container.id());
    start_at(runtime, container, pipes, path)
}

/// [`start`] into the log at `path`: kubelet's for a CRI container (WBS 3.8).
pub fn start_at(
    runtime: &Runtime,
    container: &mut Container,
    pipes: Pipes,
    path: PathBuf,
) -> Result<(), ContainerError> {
    let id = container.id().to_owned();
    let output = runtime
        .log_to(container, pipes, &path)
        .map_err(|e| ContainerError::Failed(format!("log: {e}")))?;
    std::thread::Builder::new()
        .name(format!("log-{id}"))
        .spawn(move || crate::supervision::copy_output(&id, &path, output))
        .map_err(|e| ContainerError::Failed(format!("log thread: {e}")))?;
    Ok(())
}

/// Removes the log directory of debug container `id`
/// (`/var/log/pods/nok-debug_<id>_<id>`).
pub fn remove(id: &str) {
    let file = path(id);
    let Some(pod) = file.parent().and_then(Path::parent) else {
        return;
    };
    if let Err(e) = fs::remove_dir_all(pod)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("container {id}: log {}: {e}", pod.display());
    }
}
