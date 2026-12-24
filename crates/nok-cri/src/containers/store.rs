//! The CRI containers nokd knows: records in memory and on disk, the
//! runtime through a [`Backend`].

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tonic::{Code, Status};

use super::backend::{Backend, BackendError, State};
use super::convert::{Context, convert, log_path, update_resources};
use super::error::{ConvertError, clean_absolute};
use super::mounts::{Files, resolv_conf};
use super::record::{self, MountRecord, Record};
use crate::sandbox::Pods;
use crate::sandbox::record::SandboxState;
use crate::stats::{cpu_usage, memory_usage};
use crate::v1::{
    Container, ContainerAttributes, ContainerConfig, ContainerFilter, ContainerState,
    ContainerStateValue, ContainerStats, ContainerStatsFilter, ContainerStatus, PodSandboxConfig,
    UpdateContainerResourcesRequest,
};

/// How often a stopping container is looked at.
const POLL: Duration = Duration::from_millis(100);
/// How long a container may take to end after SIGKILL.
const KILL_WAIT: Duration = Duration::from_secs(10);
const SIGKILL: i32 = 9;

pub struct Containers {
    root: PathBuf,
    backend: Arc<dyn Backend>,
    pods: Arc<Pods>,
    records: Mutex<BTreeMap<String, Record>>,
}

impl std::fmt::Debug for Containers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Containers")
            .field("root", &self.root)
            .finish()
    }
}

fn backend_status(e: BackendError) -> Status {
    match e {
        BackendError::NotFound(_) | BackendError::NoImage(_) => Status::not_found(e.to_string()),
        BackendError::Invalid(_) => Status::invalid_argument(e.to_string()),
        BackendError::NotSupported(_) => Status::unimplemented(e.to_string()),
        BackendError::Precondition(_) => Status::failed_precondition(e.to_string()),
        BackendError::Failed(_) => Status::internal(e.to_string()),
    }
}

async fn blocking<T, F>(work: F) -> Result<T, Status>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, Status> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Status::internal(format!("container task: {e}")))?
}

fn remove_dir(dir: &Path) {
    if let Err(e) = fs::remove_dir_all(dir)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("cannot remove {}: {e}", dir.display());
    }
}

/// Seconds to CRI nanoseconds.
fn nanos(seconds: Option<u64>) -> i64 {
    seconds.map_or(0, |s| {
        i64::try_from(s)
            .unwrap_or(i64::MAX)
            .saturating_mul(1_000_000_000)
    })
}

fn container_stats(
    record: Record,
    stats: nok_runtime::cgroup::Stats,
    timestamp: i64,
) -> ContainerStats {
    ContainerStats {
        attributes: Some(ContainerAttributes {
            id: record.id.clone(),
            metadata: Some(record.metadata()),
            labels: record.labels.into_iter().collect(),
            annotations: record.annotations.into_iter().collect(),
        }),
        cpu: Some(cpu_usage(&stats, timestamp)),
        memory: Some(memory_usage(&stats, timestamp)),
        writable_layer: None,
        swap: None,
        io: None,
    }
}

/// The CRI state of what the runtime says.
fn cri_state(state: Option<&State>) -> ContainerState {
    match state.map(|s| s.status) {
        Some(nok_runtime::Status::Created) => ContainerState::ContainerCreated,
        Some(nok_runtime::Status::Running) => ContainerState::ContainerRunning,
        Some(nok_runtime::Status::Stopped) => ContainerState::ContainerExited,
        None => ContainerState::ContainerUnknown,
    }
}

/// The exit code kubelet sees: a signal is 128 plus its number, an exit
/// nobody saw is 255 (as containerd).
fn exit_code(exit: Option<nok_runtime::Exit>) -> i32 {
    match exit {
        Some(nok_runtime::Exit::Code(code)) => code,
        Some(nok_runtime::Exit::Signal(signal)) => 128_i32.saturating_add(signal),
        Some(nok_runtime::Exit::Unknown) => 255,
        None => 0,
    }
}

impl Containers {
    /// Finds the records of an earlier nokd under `root`. Records whose
    /// container the runtime no longer has are dropped, and directories
    /// without a record are removed.
    pub fn open(
        root: impl Into<PathBuf>,
        backend: Arc<dyn Backend>,
        pods: Arc<Pods>,
    ) -> io::Result<Self> {
        let root = root.into();
        let (found, orphans) = record::scan(&root)?;
        for id in orphans {
            let _ = backend.remove(&id);
            remove_dir(&root.join(&id));
        }
        let mut records = BTreeMap::new();
        for r in found {
            if backend.state(&r.id).is_some() {
                records.insert(r.id.clone(), r);
            } else {
                tracing::info!(id = %r.id, "dropping the record of a container that is gone");
                remove_dir(&root.join(&r.id));
            }
        }
        if !records.is_empty() {
            tracing::info!("{} CRI containers found", records.len());
        }
        Ok(Self {
            root,
            backend,
            pods,
            records: Mutex::new(records),
        })
    }

    fn records(&self) -> MutexGuard<'_, BTreeMap<String, Record>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The full ID for `id`, which may be a unique prefix (as crictl allows).
    fn resolve(&self, id: &str) -> Result<String, Status> {
        if id.is_empty() {
            return Err(Status::invalid_argument("no container ID"));
        }
        let records = self.records();
        if records.contains_key(id) {
            return Ok(id.to_owned());
        }
        let mut found = records.keys().filter(|key| key.starts_with(id));
        match (found.next(), found.next()) {
            (Some(key), None) => Ok(key.clone()),
            (Some(_), Some(_)) => Err(Status::invalid_argument(format!(
                "container ID prefix {id} is ambiguous"
            ))),
            (None, _) => Err(Status::not_found(format!("container {id} not found"))),
        }
    }

    /// The helper command that runs `cmd` in running container `id`
    /// (`Exec`, `ExecSync`).
    pub fn exec_command(
        &self,
        id: &str,
        cmd: &[String],
        tty: bool,
    ) -> Result<std::process::Command, Status> {
        let id = self.resolve(id)?;
        if cmd.is_empty() {
            return Err(Status::invalid_argument("no command"));
        }
        self.require_started(&id)?;
        self.backend.exec(&id, cmd, tty).map_err(backend_status)
    }

    /// Fails unless container `id` (a full ID) was started and runs.
    fn require_started(&self, id: &str) -> Result<(), Status> {
        if self.is_started(id) {
            Ok(())
        } else {
            Err(Status::failed_precondition(format!(
                "container {id} is not running"
            )))
        }
    }

    /// Whether container `id` (a full ID) was started and still runs.
    pub fn is_started(&self, id: &str) -> bool {
        self.backend
            .state(id)
            .is_some_and(|s| s.status == nok_runtime::Status::Running)
    }

    /// The record of running container `id`, for `Attach`.
    pub fn attach_target(&self, id: &str) -> Result<Record, Status> {
        let id = self.resolve(id)?;
        self.require_started(&id)?;
        self.record(&id)
    }

    /// A writer of container `id`'s standard input, if it has one open.
    pub fn stdin(&self, id: &str) -> Option<std::os::fd::OwnedFd> {
        self.backend.stdin(id)
    }

    /// Closes container `id`'s standard input for good (`stdin_once`).
    pub fn close_stdin(&self, id: &str) {
        self.backend.close_stdin(id);
    }

    fn record(&self, id: &str) -> Result<Record, Status> {
        self.records()
            .get(id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("container {id} not found")))
    }

    pub async fn create(
        &self,
        sandbox_id: &str,
        config: &ContainerConfig,
        sandbox_config: Option<&PodSandboxConfig>,
    ) -> Result<String, Status> {
        let sandbox = self.pods.status(sandbox_id)?;
        if sandbox.state != SandboxState::Ready {
            return Err(Status::failed_precondition(format!(
                "sandbox {} is not ready",
                sandbox.id
            )));
        }
        let metadata = config
            .metadata
            .clone()
            .filter(|m| !m.name.is_empty())
            .ok_or_else(|| Status::invalid_argument("no container name"))?;
        let image = config
            .image
            .as_ref()
            .map(|i| i.image.clone())
            .filter(|i| !i.is_empty())
            .ok_or_else(|| Status::invalid_argument("no image"))?;
        if let Some(old) = self.records().values().find(|r| {
            r.sandbox_id == sandbox.id && r.name == metadata.name && r.attempt == metadata.attempt
        }) {
            return Err(Status::already_exists(format!(
                "container {} already is {} attempt {} in this sandbox",
                old.id, metadata.name, metadata.attempt
            )));
        }
        let log_path = log_path(&sandbox.log_directory, &config.log_path)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let resolv = resolv_conf(sandbox_config.and_then(|c| c.dns_config.as_ref()))
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let id =
            crate::sandbox::new_id().map_err(|e| Status::internal(format!("container ID: {e}")))?;

        let mut record = Record {
            id: id.clone(),
            sandbox_id: sandbox.id.clone(),
            name: metadata.name,
            attempt: metadata.attempt,
            image: image.clone(),
            image_id: String::new(),
            created_at: crate::sandbox::now(),
            labels: config.labels.clone().into_iter().collect(),
            annotations: config.annotations.clone().into_iter().collect(),
            log_path: log_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            mounts: config
                .mounts
                .iter()
                .map(|m| MountRecord {
                    container_path: m.container_path.clone(),
                    host_path: m.host_path.clone(),
                    readonly: m.readonly,
                    propagation: m.propagation,
                })
                .collect(),
            uid: 0,
            gid: 0,
            groups: Vec::new(),
            stop_signal: super::convert::SIGTERM,
            stdin: config.stdin,
            stdin_once: config.stdin_once,
            tty: config.tty,
        };
        if config.tty {
            tracing::info!(%id, "tty containers get pipes, not a pty, for now (#113)");
        }

        let backend = Arc::clone(&self.backend);
        let root = self.root.clone();
        let sandbox_dir = self.pods.root().join(&sandbox.id);
        let config = config.clone();
        let made = blocking(move || {
            let dir = root.join(&record.id);
            let result = make(
                &backend,
                &dir,
                &sandbox_dir,
                &sandbox,
                &config,
                resolv,
                &image,
                log_path.as_deref(),
                &mut record,
                &root,
            );
            if result.is_err() {
                let _ = backend.remove(&record.id);
                remove_dir(&dir);
            }
            result.map(|()| record)
        })
        .await?;
        tracing::info!(%id, name = %made.name, sandbox = %made.sandbox_id, "container created");
        self.records().insert(id.clone(), made);
        Ok(id)
    }

    pub async fn start(&self, id: &str) -> Result<(), Status> {
        let id = self.resolve(id)?;
        match self.backend.state(&id).map(|s| s.status) {
            Some(nok_runtime::Status::Created) => {}
            Some(_) => {
                return Err(Status::failed_precondition(format!(
                    "container {id} was started already"
                )));
            }
            None => return Err(Status::not_found(format!("container {id} is gone"))),
        }
        let backend = Arc::clone(&self.backend);
        let target = id.clone();
        blocking(move || backend.start(&target).map_err(backend_status)).await?;
        tracing::info!(%id, "container started");
        Ok(())
    }

    fn running(&self, id: &str) -> bool {
        self.backend
            .state(id)
            .is_some_and(|s| s.status != nok_runtime::Status::Stopped)
    }

    /// Sends `signal` and waits up to `timeout` for the container to end.
    async fn signal_and_wait(
        &self,
        id: &str,
        signal: i32,
        timeout: Duration,
    ) -> Result<bool, Status> {
        let backend = Arc::clone(&self.backend);
        let target = id.to_owned();
        match blocking(move || {
            #[cfg(target_os = "linux")]
            let before = if signal != SIGKILL && crate::lifecycle_diagnostics::enabled() {
                backend
                    .state(&target)
                    .and_then(|state| crate::lifecycle_diagnostics::process(state.pid))
            } else {
                None
            };
            let result = backend.signal(&target, signal).map_err(backend_status);
            #[cfg(target_os = "linux")]
            if let Some(before) = before {
                tracing::debug!(
                    target: "cri_lifecycle",
                    id = %target, signal, ?timeout, ?before, ?result, "stop signal"
                );
            }
            result
        })
        .await
        {
            Ok(()) => {}
            Err(error) if error.code() == Code::NotFound => return Ok(true),
            Err(error) => return Err(error),
        }
        let started = Instant::now();
        while self.running(id) {
            let elapsed = started.elapsed();
            let remaining = timeout.saturating_sub(elapsed);
            if remaining.is_zero() {
                #[cfg(target_os = "linux")]
                if crate::lifecycle_diagnostics::enabled() {
                    let process = self
                        .backend
                        .state(id)
                        .and_then(|state| crate::lifecycle_diagnostics::process(state.pid));
                    tracing::debug!(
                        target: "cri_lifecycle",
                        %id, signal, ?timeout, ?elapsed, ?process,
                        "stop wait expired"
                    );
                }
                return Ok(false);
            }
            tokio::time::sleep(POLL.min(remaining)).await;
        }
        Ok(true)
    }

    /// Stops the container: its stop signal, then SIGKILL after `timeout`.
    /// Returns once it has ended. A missing or stopped container is not an error.
    pub async fn stop(&self, id: &str, timeout: Duration) -> Result<(), Status> {
        let id = match self.resolve(id) {
            Ok(id) => id,
            Err(error) if error.code() == Code::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !self.running(&id) {
            return Ok(());
        }
        let signal = match self.record(&id) {
            Ok(record) => record.stop_signal,
            Err(error) if error.code() == Code::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !timeout.is_zero() && self.signal_and_wait(&id, signal, timeout).await? {
            tracing::info!(%id, "container stopped");
            return Ok(());
        }
        if self.signal_and_wait(&id, SIGKILL, KILL_WAIT).await? {
            tracing::info!(%id, "container killed");
            Ok(())
        } else {
            Err(Status::deadline_exceeded(format!(
                "container {id} did not end after SIGKILL"
            )))
        }
    }

    /// Kills and forgets the container. A missing container is not an error.
    pub async fn remove(&self, id: &str) -> Result<(), Status> {
        let Ok(id) = self.resolve(id) else {
            return Ok(());
        };
        let backend = Arc::clone(&self.backend);
        let target = id.clone();
        blocking(move || backend.remove(&target).map_err(backend_status)).await?;
        remove_dir(&self.root.join(&id));
        self.records().remove(&id);
        tracing::info!(%id, "container removed");
        Ok(())
    }

    /// The IDs of the containers of a sandbox.
    fn of_sandbox(&self, sandbox_id: &str) -> Vec<String> {
        self.records()
            .values()
            .filter(|r| r.sandbox_id == sandbox_id)
            .map(|r| r.id.clone())
            .collect()
    }

    /// Kills what still runs in the sandbox (`StopPodSandbox`).
    pub async fn stop_sandbox(&self, sandbox_id: &str) -> Result<(), Status> {
        for id in self.of_sandbox(sandbox_id) {
            self.stop(&id, Duration::ZERO).await?;
        }
        Ok(())
    }

    /// Removes the sandbox's containers (`RemovePodSandbox`).
    pub async fn remove_sandbox(&self, sandbox_id: &str) -> Result<(), Status> {
        for id in self.of_sandbox(sandbox_id) {
            self.remove(&id).await?;
        }
        Ok(())
    }

    pub fn list(&self, filter: Option<&ContainerFilter>) -> Vec<Container> {
        let records: Vec<Record> = self.records().values().cloned().collect();
        records
            .into_iter()
            .filter_map(|r| {
                let state = cri_state(self.backend.state(&r.id).as_ref());
                let keep = filter.is_none_or(|f| {
                    (f.id.is_empty() || r.id.starts_with(&f.id))
                        && (f.pod_sandbox_id.is_empty()
                            || r.sandbox_id.starts_with(&f.pod_sandbox_id))
                        && f.state.as_ref().is_none_or(|s| s.state == state as i32)
                        && f.label_selector
                            .iter()
                            .all(|(k, v)| r.labels.get(k) == Some(v))
                });
                keep.then(|| Container {
                    id: r.id.clone(),
                    pod_sandbox_id: r.sandbox_id.clone(),
                    metadata: Some(r.metadata()),
                    image: Some(r.image_spec()),
                    image_ref: r.image_id.clone(),
                    state: state as i32,
                    created_at: r.created_at,
                    labels: r.labels.clone().into_iter().collect(),
                    annotations: r.annotations.clone().into_iter().collect(),
                    image_id: r.image_id.clone(),
                })
            })
            .collect()
    }

    pub async fn update(&self, request: UpdateContainerResourcesRequest) -> Result<(), Status> {
        let id = self.resolve(&request.container_id)?;
        let resources = update_resources(&request).map_err(|e| match e {
            ConvertError::Unsupported(_) => Status::unimplemented(e.to_string()),
            _ => Status::invalid_argument(e.to_string()),
        })?;
        let backend = Arc::clone(&self.backend);
        // The backend checks state and holds the node table lock through the
        // update, serializing writes against start, stop and removal.
        blocking(move || backend.update(&id, &resources).map_err(backend_status)).await
    }

    pub async fn reopen_log(&self, id: &str) -> Result<(), Status> {
        let id = self.resolve(id)?;
        let backend = Arc::clone(&self.backend);
        blocking(move || backend.reopen_log(&id).map_err(backend_status)).await
    }

    /// Reads one container's cgroup without blocking the async executor.
    pub async fn stats(&self, id: &str) -> Result<ContainerStats, Status> {
        let id = self.resolve(id)?;
        let record = self.record(&id)?;
        let backend = self.backend.clone();
        blocking(move || {
            let stats = backend.stats(&id).map_err(backend_status)?;
            let timestamp = crate::sandbox::now();
            if timestamp <= 0 {
                return Err(Status::internal("system clock is before the Unix epoch"));
            }
            Ok(container_stats(record, stats, timestamp))
        })
        .await
    }

    /// Lists statistics of matching running containers.
    pub async fn list_stats(
        &self,
        filter: Option<ContainerStatsFilter>,
    ) -> Result<Vec<ContainerStats>, Status> {
        let filter = filter.unwrap_or_default();
        let filter = ContainerFilter {
            id: filter.id,
            pod_sandbox_id: filter.pod_sandbox_id,
            label_selector: filter.label_selector,
            state: Some(ContainerStateValue {
                state: ContainerState::ContainerRunning as i32,
            }),
        };
        let mut stats = Vec::new();
        for container in self.list(Some(&filter)) {
            match self.stats(&container.id).await {
                Ok(value) => stats.push(value),
                // A container can be removed after the list was taken.
                Err(e) if e.code() == tonic::Code::NotFound => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(stats)
    }

    /// The status of a container, and its record for the verbose answer.
    pub fn status(&self, id: &str) -> Result<(ContainerStatus, Record), Status> {
        let id = self.resolve(id)?;
        let r = self.record(&id)?;
        let state = self.backend.state(&id);
        let cri = cri_state(state.as_ref());
        let code = exit_code(state.and_then(|s| s.exit));
        let reason = match (cri, state) {
            (ContainerState::ContainerExited, Some(s)) if s.oom_killed => "OOMKilled",
            (ContainerState::ContainerExited, _) if code == 0 => "Completed",
            (ContainerState::ContainerExited, _) => "Error",
            (ContainerState::ContainerUnknown, _) => "Unknown",
            _ => "",
        };
        let status = ContainerStatus {
            id: r.id.clone(),
            metadata: Some(r.metadata()),
            state: cri as i32,
            created_at: r.created_at,
            started_at: nanos(state.and_then(|s| s.started)),
            finished_at: nanos(state.and_then(|s| s.finished)),
            exit_code: code,
            image: Some(r.image_spec()),
            image_ref: r.image_id.clone(),
            reason: reason.to_owned(),
            message: String::new(),
            labels: r.labels.clone().into_iter().collect(),
            annotations: r.annotations.clone().into_iter().collect(),
            mounts: r.cri_mounts(),
            log_path: r.log_path.clone(),
            resources: None,
            image_id: r.image_id.clone(),
            user: Some(r.user()),
            stop_signal: 0,
        };
        Ok((status, r))
    }

    /// The statuses of a sandbox's containers (`PodSandboxStatus`).
    pub fn statuses_of(&self, sandbox_id: &str) -> Vec<ContainerStatus> {
        self.of_sandbox(sandbox_id)
            .iter()
            .filter_map(|id| self.status(id).ok().map(|(s, _)| s))
            .collect()
    }
}

/// Writes the container's files, makes its root filesystem and the runtime
/// container. Blocking.
#[allow(clippy::too_many_arguments)]
fn make(
    backend: &Arc<dyn Backend>,
    dir: &Path,
    sandbox_dir: &Path,
    sandbox: &crate::sandbox::record::Record,
    config: &ContainerConfig,
    resolv: Option<String>,
    image: &str,
    log: Option<&Path>,
    record: &mut Record,
    root: &Path,
) -> Result<(), Status> {
    let io = |what: &str| {
        let what = what.to_owned();
        move |e: io::Error| Status::internal(format!("{what}: {e}"))
    };
    fs::create_dir_all(dir).map_err(io("container directory"))?;
    let mut files = Files::default();
    if let Some(text) = resolv {
        let path = dir.join("resolv.conf");
        fs::write(&path, text).map_err(io("resolv.conf"))?;
        files.resolv_conf = Some(path);
    }
    if let Some(name) = &sandbox.hostname {
        let path = dir.join("hostname");
        fs::write(&path, format!("{name}\n")).map_err(io("hostname"))?;
        files.hostname = Some(path);
    }
    // As containerd: a missing host directory is made.
    for m in &config.mounts {
        let host = Path::new(&m.host_path);
        if clean_absolute(&m.host_path) && fs::symlink_metadata(host).is_err() {
            fs::create_dir_all(host).map_err(io(&format!("mount source {}", m.host_path)))?;
        }
    }
    let prepared = backend.prepare(&record.id, image).map_err(backend_status)?;
    let context = Context {
        id: &record.id,
        config,
        sandbox,
        sandbox_dir,
        files: &files,
    };
    let converted =
        convert(context, &prepared).map_err(|e| Status::invalid_argument(e.to_string()))?;
    record.image_id = prepared.image_id;
    record.uid = converted.user.uid;
    record.gid = converted.user.gid;
    record.groups = converted.user.groups;
    record.stop_signal = converted.stop_signal;
    // Before the container: a restarted nokd knows it is kubelet's.
    record.save(root).map_err(io("container record"))?;
    backend
        .create(&record.id, &converted.config, log, record.stdin)
        .map_err(backend_status)
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
