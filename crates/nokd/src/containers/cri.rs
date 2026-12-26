//! Kubelet's containers (WBS 3.8, #108) on the node of the debug
//! containers: the same runtime, watch thread, overlay root, image store
//! and log copy. nok-cri decides what to run; this runs it.

use std::fs::File;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nok_cri::containers::apparmor::Profile;
use nok_cri::containers::convert::Prepared;
use nok_cri::containers::user::MAX_FILE;
use nok_cri::containers::{Backend, BackendError, ExecSyncCommand, State};
use nok_image::config::parse_config;
use nok_image::snapshot::Snapshotter;
use nok_image::store::read_blob;
use nok_runtime::apparmor::AppArmor;
use nok_runtime::config::{Config, NamespaceType, Resources};
use nok_runtime::{Container, Error as RunError, Runtime, Status, Stdio};
use rustix::fs::{Mode, OFlags, ResolveFlags};
use rustix::process::Signal;

use crate::apparmor::Policy;

use super::logs;
use super::node::{Entry, Node, lock};

mod metrics;
mod stop_start;
use stop_start::RecentTerm;

/// How long a killed container may take to be reaped before it is deleted.
const REAP_WAIT: Duration = Duration::from_secs(10);

/// The node, as nok-cri's backend.
#[derive(Debug)]
pub struct Cri(Arc<Node>, Policy);

#[derive(Debug)]
pub(super) enum LocalPidInit {
    Created,
    Started(Instant),
}

fn failed(context: &str) -> impl FnOnce(String) -> BackendError + '_ {
    move |e| BackendError::Failed(format!("{context}: {e}"))
}

fn run_error(id: &str, e: RunError) -> BackendError {
    match e {
        RunError::Exists(_) => BackendError::Failed(format!("container {id} exists")),
        other => BackendError::Failed(other.to_string()),
    }
}

/// Reads `path` inside `root` without leaving it: an image's symlink cannot
/// point the read at the host (`RESOLVE_IN_ROOT`). Missing is empty.
fn read_in_root(root: &Path, path: &str, max: u64) -> Result<Vec<u8>, String> {
    let dir = rustix::fs::open(
        root,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open {}: {e}", root.display()))?;
    let fd = match rustix::fs::openat2(
        &dir,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(Vec::new()),
        Err(e) => return Err(format!("open {path} in the image: {e}")),
    };
    let mut bytes = Vec::new();
    File::from(fd)
        .take(max)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {path} in the image: {e}"))?;
    Ok(bytes)
}

impl Cri {
    pub fn new(node: Arc<Node>, policy: Policy) -> Self {
        Self(node, policy)
    }

    /// Waits until the watch thread has reaped `id`.
    fn wait_stopped(&self, id: &str) -> bool {
        let started = Instant::now();
        while started.elapsed() < REAP_WAIT {
            let stopped = lock(&self.0.table)
                .get(id)
                .is_none_or(|e| self.0.runtime.status(&e.container) == Status::Stopped);
            if stopped {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

fn approved_apparmor(
    runtime: &Runtime,
    container: &Container,
    policy: &Policy,
) -> Result<Option<String>, BackendError> {
    let profile = runtime
        .apparmor(container)
        .map_err(|e| run_error(container.id(), e))?;
    policy.verify(profile.as_ref())?;
    Ok(match profile {
        Some(AppArmor::Profile { name, .. }) => Some(name),
        _ => None,
    })
}

pub(super) fn verify_apparmor(
    runtime: &Runtime,
    container: &Container,
    policy: &Policy,
) -> Result<(), BackendError> {
    if let Some(name) = approved_apparmor(runtime, container, policy)?
        && runtime.status(container) == Status::Running
    {
        runtime
            .verify_apparmor(container, &name)
            .map_err(|e| BackendError::Precondition(e.to_string()))?;
    }
    Ok(())
}

impl Cri {
    fn prepare_exec<T>(
        &self,
        id: &str,
        prepare: impl FnOnce(&Runtime, &Container) -> Result<T, nok_runtime::Error>,
    ) -> Result<T, BackendError> {
        const RETRY_INTERVAL: Duration = Duration::from_millis(10);
        let node = &self.0;
        let mut target = None;
        loop {
            let remaining = {
                let table = lock(&node.table);
                let container = &table
                    .get(id)
                    .filter(|e| e.cri)
                    .ok_or_else(|| BackendError::NotFound(id.to_owned()))?
                    .container;
                let identity = (container.pid(), container.start_time());
                if *target.get_or_insert(identity) != identity {
                    return Err(BackendError::Precondition(format!(
                        "container {id} changed during exec setup"
                    )));
                }
                let remaining = match approved_apparmor(&node.runtime, container, &self.1)? {
                    Some(name) if node.runtime.status(container) == Status::Running => node
                        .runtime
                        .exec_apparmor_wait(container, &name)
                        .map_err(|e| BackendError::Precondition(e.to_string()))?,
                    _ => None,
                };
                let Some(remaining) = remaining else {
                    return prepare(&node.runtime, container).map_err(|e| run_error(id, e));
                };
                remaining
            };
            // Stop and the exit watcher can take the table while init approaches exec.
            std::thread::sleep(remaining.min(RETRY_INTERVAL));
        }
    }
}

impl Backend for Cri {
    fn supports_recursive_read_only(&self) -> bool {
        true
    }

    fn apparmor(&self, profile: Profile) -> Result<Option<AppArmor>, BackendError> {
        self.1.select(profile)
    }

    fn prepare(&self, id: &str, image: &str) -> Result<Prepared, BackendError> {
        let node = &self.0;
        // Until the root filesystem records its layers.
        let _preparing = node.store.gc_lock().blocking_read();
        let records = node
            .store
            .refs()
            .map_err(|e| failed("image store")(e.to_string()))?;
        let image_id = nok_cri::images::convert::resolve(image, &records)
            .map_err(|e| BackendError::Failed(e.to_string()))?
            .ok_or_else(|| BackendError::NoImage(image.to_owned()))?;
        let record = records
            .into_iter()
            .find(|r| r.config == image_id)
            .ok_or_else(|| BackendError::NoImage(image.to_owned()))?;
        let bytes = read_blob(
            &node.store,
            &record.config,
            nok_image::limits::MAX_CONFIG as u64,
        )
        .map_err(|e| failed("image config")(e.to_string()))?;
        let config = parse_config(&bytes).map_err(|e| failed("image config")(e.to_string()))?;
        let lowers = node
            .layers
            .unpack_image(&node.store, &record)
            .map_err(|e| failed("layers")(e.to_string()))?;
        let rootfs = node
            .overlay
            .prepare(id, &lowers)
            .map_err(|e| failed("root filesystem")(e.to_string()))?;
        let passwd = read_in_root(&rootfs, "etc/passwd", MAX_FILE).map_err(BackendError::Failed)?;
        let group = read_in_root(&rootfs, "etc/group", MAX_FILE).map_err(BackendError::Failed)?;
        Ok(Prepared {
            rootfs,
            image_id: image_id.to_string(),
            image: config.config,
            passwd,
            group,
        })
    }

    fn create(
        &self,
        id: &str,
        config: &Config,
        log: Option<&Path>,
        stdin: bool,
    ) -> Result<(), BackendError> {
        let node = &self.0;
        if lock(&node.table).contains_key(id) {
            return Err(BackendError::Failed(format!("container {id} exists")));
        }
        let (mut stdio, pipes) = match log {
            Some(_) => {
                let (stdio, pipes) =
                    logs::pipes().map_err(|e| BackendError::Failed(e.to_string()))?;
                (stdio, Some(pipes))
            }
            None => (Stdio::default(), None),
        };
        // WBS 3.11: the container reads a pipe that Attach writes.
        let input = if stdin {
            let (reader, writer) =
                std::io::pipe().map_err(|e| BackendError::Failed(format!("input pipe: {e}")))?;
            stdio.stdin = Some(OwnedFd::from(reader));
            Some(OwnedFd::from(writer))
        } else {
            None
        };
        let mut container = node
            .runtime
            .create(id, config, stdio)
            .map_err(|e| run_error(id, e))?;
        let kept = (|| {
            let log = match (log, pipes) {
                (Some(path), Some(pipes)) => logs::start_at(
                    &node.runtime,
                    &mut container,
                    pipes,
                    PathBuf::from(path),
                    true,
                )
                .map_err(|e| e.to_string())?,
                _ => None,
            };
            if let Some(writer) = input {
                node.runtime
                    .keep_stdin(&mut container, writer)
                    .map_err(|e| format!("input pipe: {e}"))?;
            }
            Ok(log)
        })();
        let log = match kept {
            Ok(log) => log,
            Err(e) => {
                let _ = node.runtime.kill(&container, Signal::KILL);
                let _ = node.runtime.wait(&mut container);
                let _ = node.runtime.delete(container);
                return Err(BackendError::Failed(e));
            }
        };
        let mut table = lock(&node.table);
        if let Some(pidfd) = container.pidfd()
            && let Err(e) = node.watcher.watch(id, pidfd)
        {
            tracing::error!("container {id}: cannot watch it: {e}");
        }
        table.insert(
            id.to_owned(),
            Entry {
                container,
                record: None,
                cri: true,
                local_pid_init: config
                    .linux
                    .namespaces
                    .iter()
                    .any(|ns| ns.typ == NamespaceType::Pid && ns.path.is_none())
                    .then_some(LocalPidInit::Created),
                log,
            },
        );
        Ok(())
    }

    fn watch_exits(&self, store: std::sync::Weak<nok_cri::containers::Containers>) {
        let _ = self.0.cri_exits.set(store);
    }

    fn start(&self, id: &str) -> Result<(), BackendError> {
        let node = &self.0;
        let mut table = lock(&node.table);
        let entry = table
            .get_mut(id)
            .filter(|e| e.cri)
            .ok_or_else(|| BackendError::NotFound(id.to_owned()))?;
        node.runtime
            .start(&mut entry.container)
            .map_err(|e| run_error(id, e))?;
        if matches!(entry.local_pid_init, Some(LocalPidInit::Created)) {
            entry.local_pid_init = Some(LocalPidInit::Started(Instant::now()));
        }
        Ok(())
    }

    fn signal(&self, id: &str, signal: i32) -> Result<(), BackendError> {
        let node = &self.0;
        let signal = Signal::from_named_raw(signal)
            .ok_or_else(|| BackendError::Failed(format!("signal {signal} cannot be sent")))?;
        let table = lock(&node.table);
        let entry = table
            .get(id)
            .filter(|e| e.cri)
            .ok_or_else(|| BackendError::NotFound(id.to_owned()))?;
        if node.runtime.status(&entry.container) == Status::Stopped {
            return Ok(());
        }
        if let Some(target) = RecentTerm::capture(entry, signal) {
            drop(table);
            return target.send(id).map_err(|source| {
                run_error(
                    id,
                    RunError::Io {
                        context: "pidfd_send_signal".into(),
                        source: source.into(),
                    },
                )
            });
        }
        match node.runtime.kill(&entry.container, signal) {
            Ok(()) | Err(RunError::Ended(_)) => Ok(()),
            Err(error) => Err(run_error(id, error)),
        }
    }

    fn state(&self, id: &str) -> Option<State> {
        let node = &self.0;
        let table = lock(&node.table);
        let entry = table.get(id).filter(|e| e.cri)?;
        let c = &entry.container;
        let state = c.state();
        Some(State {
            status: node.runtime.status(c),
            created: state.created,
            started: state.started,
            finished: state.finished,
            exit: c.exit(),
            oom_killed: c.oom_killed(),
            pid: state.pid,
        })
    }

    fn update(&self, id: &str, resources: &Resources) -> Result<(), BackendError> {
        let node = &self.0;
        let table = lock(&node.table);
        let entry = table
            .get(id)
            .filter(|e| e.cri)
            .ok_or_else(|| BackendError::NotFound(id.to_owned()))?;
        node.runtime
            .update(&entry.container, resources)
            .map_err(|e| match &e {
                RunError::Ended(_) => BackendError::Precondition(e.to_string()),
                RunError::Config(_) => BackendError::Invalid(e.to_string()),
                RunError::Io { source, .. } => match source.kind() {
                    std::io::ErrorKind::InvalidInput => BackendError::Invalid(e.to_string()),
                    std::io::ErrorKind::Unsupported => BackendError::NotSupported(e.to_string()),
                    _ => BackendError::Failed(e.to_string()),
                },
                _ => BackendError::Failed(e.to_string()),
            })
    }

    fn stats(&self, id: &str) -> Result<nok_runtime::cgroup::Stats, BackendError> {
        let node = &self.0;
        let table = lock(&node.table);
        let entry = table
            .get(id)
            .filter(|e| e.cri)
            .ok_or_else(|| BackendError::NotFound(id.to_owned()))?;
        node.runtime
            .stats(&entry.container)
            .map_err(|e| run_error(id, e))
    }

    fn metrics(
        &self,
        labels: nok_cri::metrics::ContainerLabels<'_>,
        deadline: Instant,
    ) -> Result<Option<Vec<nok_cri::v1::Metric>>, tonic::Status> {
        metrics::collect(&self.0, labels, deadline)
    }

    fn reopen_log(&self, id: &str) -> Result<(), BackendError> {
        let node = &self.0;
        // Keep the entry until reopening has completed, serializing against
        // CRI start, signal and removal. The copier never takes this lock.
        let table = lock(&node.table);
        let entry = table
            .get(id)
            .filter(|e| e.cri)
            .ok_or_else(|| BackendError::NotFound(id.to_owned()))?;
        if node.runtime.status(&entry.container) != Status::Running {
            return Err(BackendError::Precondition(format!(
                "container {id} is not running"
            )));
        }
        let log = entry.log.as_ref().ok_or_else(|| {
            BackendError::Precondition(format!("container {id} has no active log writer"))
        })?;
        log.reopen().map_err(|e| {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                BackendError::Precondition(format!("container {id} has no active log writer"))
            } else {
                BackendError::Failed(format!("container {id}: reopen log: {e}"))
            }
        })
    }

    fn exec(&self, id: &str, cmd: &[String], tty: bool) -> Result<Command, BackendError> {
        self.prepare_exec(id, |runtime, container| {
            runtime.exec_command(container, cmd, tty)
        })
    }

    fn exec_sync(&self, id: &str, cmd: &[String]) -> Result<ExecSyncCommand, BackendError> {
        self.prepare_exec(id, |runtime, container| {
            if runtime.exec_sync_test_eligible(container) {
                runtime
                    .exec_sync_command(container, cmd)
                    .map(ExecSyncCommand::Managed)
            } else {
                runtime
                    .exec_command(container, cmd, false)
                    .map(ExecSyncCommand::Legacy)
            }
        })
    }

    fn stdin(&self, id: &str) -> Option<OwnedFd> {
        let table = lock(&self.0.table);
        let entry = table.get(id).filter(|e| e.cri)?;
        entry.container.stdin()?.try_clone_to_owned().ok()
    }

    fn close_stdin(&self, id: &str) {
        let node = &self.0;
        let mut table = lock(&node.table);
        if let Some(entry) = table.get_mut(id).filter(|e| e.cri)
            && let Err(e) = node.runtime.close_stdin(&mut entry.container)
        {
            tracing::warn!("container {id}: closing its input: {e}");
        }
    }

    fn remove(&self, id: &str) -> Result<(), BackendError> {
        let node = &self.0;
        let known = lock(&node.table).get(id).is_some_and(|e| e.cri);
        if known {
            self.signal(id, Signal::KILL.as_raw())?;
            if !self.wait_stopped(id) {
                return Err(BackendError::Failed(format!(
                    "container {id} did not end after SIGKILL"
                )));
            }
            let entry = lock(&node.table).remove(id);
            if let Some(entry) = entry {
                // The state file stays if this fails: a restarted nokd finds it.
                node.runtime
                    .delete(entry.container)
                    .map_err(|e| run_error(id, e))?;
            }
        }
        // Also after a failed create: the root filesystem may be there alone.
        node.overlay
            .remove(id)
            .map_err(|e| failed("root filesystem")(e.to_string()))
    }
}
