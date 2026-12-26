//! The CRI containers nokd knows: records in memory and on disk, the
//! runtime through a [`Backend`].

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use tonic::{Code, Status};

#[cfg(target_os = "linux")]
use super::backend::ExecSyncCommand;
use super::backend::{Backend, BackendError, State};
use super::convert::{Context, convert, log_path, update_resources, wanted_user};
use super::error::{ConvertError, clean_absolute};
use super::mounts::{Files, resolv_conf};
use super::record::{self, MountRecord, Record};
use crate::metrics::ContainerLabels;
use crate::nri::api::ContainerState as NriState;
use crate::nri::{Event, Hook, Nri, attempt::Attempt};
use crate::sandbox::Pods;
use crate::sandbox::record::SandboxState;
use crate::stats::{cpu_usage, memory_usage};
use crate::v1::{
    Container, ContainerAttributes, ContainerConfig, ContainerFilter, ContainerMetrics,
    ContainerState, ContainerStateValue, ContainerStats, ContainerStatsFilter, ContainerStatus,
    PodSandboxConfig, UpdateContainerResourcesRequest,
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
    nri: OnceLock<Arc<Nri>>,
    exits: Mutex<BTreeMap<String, Exit>>,
}

#[derive(Debug, Clone, Copy)]
enum Exit {
    Starting { exited: bool },
    Published,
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

fn metrics_deadline() -> Status {
    Status::deadline_exceeded("container metrics deadline exceeded")
}

fn check_metrics_deadline(deadline: Instant) -> Result<(), Status> {
    if Instant::now() >= deadline {
        return Err(metrics_deadline());
    }
    Ok(())
}

/// The small part of a CRI record needed to attribute a metrics sample.
struct MetricTarget {
    id: String,
    name: String,
    attempt: u32,
    created_at: i64,
}

impl MetricTarget {
    fn new(record: &Record) -> Self {
        Self {
            id: record.id.clone(),
            name: record.name.clone(),
            attempt: record.attempt,
            created_at: record.created_at,
        }
    }

    fn still_matches(&self, records: &BTreeMap<String, Record>, pod_id: &str) -> bool {
        records.get(&self.id).is_some_and(|record| {
            record.sandbox_id == pod_id
                && record.created_at == self.created_at
                && record.name == self.name
                && record.attempt == self.attempt
        })
    }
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

/// The CRI state, publishing an exit only once its result has been collected.
fn cri_state(state: Option<&State>) -> ContainerState {
    use nok_runtime::Status::{Created, Running, Stopped};

    let Some(state) = state else {
        return ContainerState::ContainerUnknown;
    };
    match state.status {
        Stopped if state.exit.is_some() => ContainerState::ContainerExited,
        Running => ContainerState::ContainerRunning,
        // The pidfd can become readable before the watcher records the exit.
        Stopped if state.started.is_some() => ContainerState::ContainerRunning,
        Created | Stopped => ContainerState::ContainerCreated,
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
            match backend.remove(&id) {
                Ok(()) => remove_dir(&root.join(&id)),
                Err(error) => tracing::warn!(%id, %error, "could not remove orphan CRI container"),
            }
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
            nri: OnceLock::new(),
            exits: Mutex::default(),
        })
    }

    pub(crate) fn enable_nri(self: &Arc<Self>, nri: Arc<Nri>) {
        if self.nri.set(nri).is_ok() {
            let mut exits = self.exits.lock().unwrap_or_else(|error| error.into_inner());
            for id in self.records().keys() {
                if !self.running(id) {
                    exits.insert(id.clone(), Exit::Published);
                }
            }
            drop(exits);
            self.backend.watch_exits(Arc::downgrade(self));
        }
    }

    pub(crate) fn nri_mount_conflict(&self) -> bool {
        self.records().values().any(|record| {
            record
                .mounts
                .iter()
                .any(|mount| crate::nri::exposes_socket(Path::new(&mount.host_path)))
        })
    }

    /// Runs on the pidfd watch thread. Enqueues only and never waits for RPCs.
    pub fn container_exited(&self, id: &str) {
        if let Some(nri) = self.nri.get() {
            let _ = nri.publish(|| {
                let record = self.record(id).ok()?;
                let mut exits = self.exits.lock().unwrap_or_else(|error| error.into_inner());
                match exits.get_mut(id) {
                    Some(Exit::Starting { exited }) => {
                        *exited = true;
                        None
                    }
                    Some(Exit::Published) => None,
                    None => {
                        exits.insert(id.to_owned(), Exit::Published);
                        self.event(Hook::Stop, &record, NriState::ContainerStopped)
                    }
                }
            });
        }
    }

    fn event(&self, hook: Hook, record: &Record, state: NriState) -> Option<Event> {
        self.pods
            .status(&record.sandbox_id)
            .ok()
            .map(|pod| Event::container(hook, &pod, record, state))
    }

    fn records(&self) -> MutexGuard<'_, BTreeMap<String, Record>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The full ID for `id`, which may be a unique prefix (as crictl allows).
    pub(crate) fn resolve(&self, id: &str) -> Result<String, Status> {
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
    pub async fn exec_command(
        &self,
        id: &str,
        cmd: Vec<String>,
        tty: bool,
    ) -> Result<std::process::Command, Status> {
        let id = self.exec_target(id, &cmd)?;
        let backend = Arc::clone(&self.backend);
        blocking(move || backend.exec(&id, &cmd, tty).map_err(backend_status)).await
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn exec_sync_command(
        &self,
        id: &str,
        cmd: Vec<String>,
    ) -> Result<ExecSyncCommand, Status> {
        let id = self.exec_target(id, &cmd)?;
        let backend = Arc::clone(&self.backend);
        blocking(move || {
            if super::exec_sync_test::enabled() {
                backend.exec_sync(&id, &cmd)
            } else {
                backend.exec(&id, &cmd, false).map(ExecSyncCommand::Legacy)
            }
            .map_err(backend_status)
        })
        .await
    }

    fn exec_target(&self, id: &str, cmd: &[String]) -> Result<String, Status> {
        let id = self.resolve(id)?;
        if cmd.is_empty() {
            return Err(Status::invalid_argument("no command"));
        }
        self.require_started(&id)?;
        Ok(id)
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

    pub(crate) fn record(&self, id: &str) -> Result<Record, Status> {
        self.records()
            .get(id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("container {id} not found")))
    }

    pub(crate) fn supports_recursive_read_only(&self) -> bool {
        self.backend.supports_recursive_read_only()
    }

    pub async fn create(
        &self,
        sandbox_id: &str,
        config: &ContainerConfig,
        sandbox_config: Option<&PodSandboxConfig>,
    ) -> Result<String, Status> {
        self.create_attempt(sandbox_id, config, sandbox_config, None)
            .await
    }

    pub(crate) async fn create_attempt(
        &self,
        sandbox_id: &str,
        config: &ContainerConfig,
        sandbox_config: Option<&PodSandboxConfig>,
        attempt: Option<&Attempt>,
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
        wanted_user(config)
            .and_then(|wanted| wanted.validate_ids())
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        super::mounts::validate_recursive_read_only(config)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if config.mounts.iter().any(|mount| mount.recursive_read_only)
            && !self.supports_recursive_read_only()
        {
            return Err(Status::failed_precondition(
                "the active container backend does not support recursive read-only mounts",
            ));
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
                    recursive_read_only: m.recursive_read_only,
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

        if let Some(attempt) = attempt {
            if config
                .mounts
                .iter()
                .any(|mount| crate::nri::exposes_socket(Path::new(&mount.host_path)))
            {
                return Err(Status::invalid_argument(
                    "mount source exposes the private NRI socket",
                ));
            }
            attempt
                .check(Event::container(
                    Hook::Create,
                    &sandbox,
                    &record,
                    NriState::ContainerCreated,
                ))
                .await?;
        }
        let backend = Arc::clone(&self.backend);
        let root = self.root.clone();
        let sandbox_dir = self.pods.root().join(&sandbox.id);
        let staged = attempt.is_some();
        let created_log = log_path.clone().filter(|path| {
            staged
                && fs::symlink_metadata(path)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        });
        let config = config.clone();
        let rollback_log = created_log.clone();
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
                staged,
            );
            if result.is_err() {
                undo_create(&*backend, &record.id, &dir, rollback_log.as_deref());
            }
            result.map(|()| record)
        })
        .await?;
        if let Some(attempt) = attempt
            && let Err(error) = attempt.commit().and_then(|()| {
                made.publish(&self.root)
                    .map_err(|error| Status::internal(format!("save container: {error}")))
            })
        {
            let backend = Arc::clone(&self.backend);
            let dir = self.root.join(&id);
            blocking(move || {
                undo_create(&*backend, &id, &dir, created_log.as_deref());
                Ok(())
            })
            .await?;
            return Err(error);
        }
        tracing::info!(%id, name = %made.name, sandbox = %made.sandbox_id, "container created");
        self.records().insert(id.clone(), made);
        if attempt.is_some() && !self.running(&id) {
            self.container_exited(&id);
        }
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
        let nri = self.nri.get();
        if nri.is_some() {
            let mut exits = self.exits.lock().unwrap_or_else(|error| error.into_inner());
            if matches!(exits.get(&id), Some(Exit::Published)) {
                return Err(Status::failed_precondition("container already exited"));
            }
            exits.insert(id.clone(), Exit::Starting { exited: false });
        }
        let backend = Arc::clone(&self.backend);
        let target = id.clone();
        let started = blocking(move || backend.start(&target).map_err(backend_status)).await;
        if let Some(nri) = nri {
            let mut ended = false;
            let replies = nri.publish(|| {
                let mut exits = self.exits.lock().unwrap_or_else(|error| error.into_inner());
                ended = matches!(exits.remove(&id), Some(Exit::Starting { exited: true }));
                if started.is_ok() {
                    let record = self.record(&id).ok()?;
                    self.event(Hook::Start, &record, NriState::ContainerRunning)
                } else {
                    None
                }
            });
            if ended || !self.running(&id) {
                self.container_exited(&id);
            }
            if let Some(replies) = replies {
                let _ = replies.finish(false).await;
            }
        }
        started?;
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
        match blocking(move || backend.signal(&target, signal).map_err(backend_status)).await {
            Ok(()) => {}
            Err(error) if error.code() == Code::NotFound => return Ok(true),
            Err(error) => return Err(error),
        }
        let started = Instant::now();
        while self.running(id) {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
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
            self.container_exited(&id);
            return Ok(());
        }
        let signal = match self.record(&id) {
            Ok(record) => record.stop_signal,
            Err(error) if error.code() == Code::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !timeout.is_zero() && self.signal_and_wait(&id, signal, timeout).await? {
            self.container_exited(&id);
            tracing::info!(%id, "container stopped");
            return Ok(());
        }
        if self.signal_and_wait(&id, SIGKILL, KILL_WAIT).await? {
            self.container_exited(&id);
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
        if self.nri.get().is_some() {
            self.stop(&id, Duration::ZERO).await?;
        }
        let backend = Arc::clone(&self.backend);
        let target = id.clone();
        blocking(move || backend.remove(&target).map_err(backend_status)).await?;
        remove_dir(&self.root.join(&id));
        if let Some(nri) = self.nri.get() {
            if let Some(replies) = nri.publish(|| {
                self.exits
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&id);
                let record = self.records().remove(&id)?;
                self.event(Hook::Remove, &record, NriState::ContainerStopped)
            }) {
                let _ = replies.finish(false).await;
            }
        } else {
            self.records().remove(&id);
        }
        tracing::info!(%id, "container removed");
        Ok(())
    }

    /// The IDs of the containers of a sandbox.
    pub(crate) fn of_sandbox(&self, sandbox_id: &str) -> Vec<String> {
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

    /// Samples running containers for the exact sandbox ID. The admission
    /// limit bounds candidate records, including ones that stop before sampling.
    pub async fn metrics_for_pod(
        &self,
        pod_id: &str,
        namespace: &str,
        pod: &str,
        deadline: Instant,
        max_containers: usize,
        response_limit: usize,
    ) -> Result<Vec<ContainerMetrics>, Status> {
        check_metrics_deadline(deadline)?;
        let targets = {
            let records = self.records();
            let mut targets = Vec::new();
            for record in records.values() {
                check_metrics_deadline(deadline)?;
                if record.sandbox_id == pod_id {
                    if targets.len() == max_containers {
                        return Err(Status::resource_exhausted(
                            "container metrics target limit exceeded",
                        ));
                    }
                    targets.push(MetricTarget::new(record));
                }
            }
            targets
        };

        let mut sampled = Vec::new();
        let mut remaining = response_limit;
        for target in targets {
            check_metrics_deadline(deadline)?;
            if !target.still_matches(&self.records(), pod_id) {
                continue;
            }
            let backend = Arc::clone(&self.backend);
            let id = target.id.clone();
            let name = target.name.clone();
            let namespace = namespace.to_owned();
            let pod = pod.to_owned();
            let work = blocking(move || {
                check_metrics_deadline(deadline)?;
                backend.metrics(
                    ContainerLabels {
                        container: &name,
                        id: &id,
                        namespace: &namespace,
                        pod: &pod,
                    },
                    deadline,
                )
            });
            // Await the blocking worker even after the cooperative deadline
            // expires, so the caller's collection slot covers the actual work.
            let observed = work.await;
            // A provider error still matters if the sampled CRI record exists.
            if !target.still_matches(&self.records(), pod_id) {
                continue;
            }
            let Some(metrics) = observed? else {
                continue;
            };
            check_metrics_deadline(deadline)?;
            let message = ContainerMetrics {
                container_id: target.id.clone(),
                metrics,
            };
            // PodSandboxMetrics.container_metrics is a repeated message at tag 3.
            remaining = remaining
                .checked_sub(prost::encoding::message::encoded_len(3, &message))
                .ok_or_else(|| {
                    Status::resource_exhausted("container metrics response limit exceeded")
                })?;
            sampled.push((target, message));
        }

        let records = self.records();
        let metrics = sampled
            .into_iter()
            .filter(|(target, _)| target.still_matches(&records, pod_id))
            .map(|(_, message)| message)
            .collect();
        check_metrics_deadline(deadline)?;
        Ok(metrics)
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

fn undo_create(backend: &dyn Backend, id: &str, dir: &Path, log: Option<&Path>) {
    if let Err(error) = backend.remove(id) {
        tracing::warn!(%id, %error, "CRI rollback left an orphan for recovery");
        return;
    }
    if let Some(log) = log
        && let Err(error) = fs::remove_file(log)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%id, %error, "CRI rollback could not remove the log");
    }
    remove_dir(dir);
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
    staged: bool,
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
    let mut converted =
        convert(context, &prepared).map_err(|e| Status::invalid_argument(e.to_string()))?;
    converted.config.process.apparmor = backend
        .apparmor(converted.apparmor)
        .map_err(backend_status)?;
    record.image_id = prepared.image_id;
    record.uid = converted.user.uid;
    record.gid = converted.user.gid;
    record.groups = converted.user.groups;
    record.stop_signal = converted.stop_signal;
    // Before the container: a restarted nokd knows it is kubelet's.
    if staged {
        record.stage(root)
    } else {
        record.save(root)
    }
    .map_err(io("container record"))?;
    backend
        .create(&record.id, &converted.config, log, record.stdin)
        .map_err(backend_status)
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
