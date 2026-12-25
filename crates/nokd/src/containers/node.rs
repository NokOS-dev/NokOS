//! The node's debug containers (issue #82 §2): pull (WBS 2.5) and unpack
//! (2.6), overlay root filesystems (2.6), the runtime (2.8~2.10) and one
//! watch thread for every container (2.11, [`super::watch`]).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use nok_image::config::{ImageConfig, parse_config};
use nok_image::platform::Wanted;
use nok_image::reference::Reference;
use nok_image::registry::client::Client;
use nok_image::registry::config::RegistryConfig;
use nok_image::registry::http::{CA_BUNDLE, load_roots, roots_from};
use nok_image::snapshot::{self, Overlay, Snapshotter};
use nok_image::store::{self, Store, read_blob};
use nok_image::unpack::apply::Options;
use nok_image::unpack::layers::Layers;
use nok_runtime::{Container, Error as RunError, Runtime, Status};
use rustix::process::Signal;
use tokio::sync::Semaphore;

use super::cri::LocalPidInit;
use super::logs;
use super::record::{Record, Records};
use super::watch::Watcher;
use super::{ContainerError, Containers, Info, Pulled, RunSpec, spec};
use crate::apparmor::Policy;
use crate::supervision::{LogHandle, Recovered};

/// Containers made through the management API at once.
pub const MAX_CONTAINERS: usize = 32;
/// Pulls at once.
const MAX_PULLS: usize = 2;

#[derive(Debug)]
pub(super) struct Entry {
    pub(super) container: Container,
    /// `None` for a container not made through the management API.
    pub(super) record: Option<Record>,
    /// Kubelet's (WBS 3.8): the management API neither shows nor touches it.
    pub(super) cri: bool,
    /// Tracks the initial TERM window for a newly created CRI PID namespace.
    pub(super) local_pid_init: Option<LocalPidInit>,
    pub(super) log: Option<LogHandle>,
}

pub(super) type Table = Arc<Mutex<BTreeMap<String, Entry>>>;

pub(super) fn lock(table: &Table) -> MutexGuard<'_, BTreeMap<String, Entry>> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A debug container of the management API; CRI containers are not found.
fn debug_entry<'a>(
    table: &'a BTreeMap<String, Entry>,
    id: &str,
) -> Result<&'a Entry, ContainerError> {
    table
        .get(id)
        .filter(|entry| !entry.cri)
        .ok_or_else(|| ContainerError::NotFound(id.to_owned()))
}

/// The image store, unpacked layers and registry client, opened once and
/// shared by the debug containers and the CRI (WBS 3.7): opening the store
/// twice would empty the other's `ingest/`, and the GC lock lives in it.
#[derive(Debug, Clone)]
pub struct ImageParts {
    pub store: Arc<Store>,
    pub layers: Arc<Layers>,
    pub client: Arc<Client>,
}

impl ImageParts {
    /// Opens `/var/lib/nok/images`. Blocks.
    pub fn open(registry: RegistryConfig) -> Result<Self, ContainerError> {
        let store = Store::open(store::ROOT).map_err(|e| failed("image store")(e.to_string()))?;
        let layers = Layers::open(&store, Options::for_this_process())
            .map_err(|e| failed("layers")(e.to_string()))?;
        let roots = match load_roots(std::path::Path::new(CA_BUNDLE), &registry.extra_ca) {
            Ok(roots) => roots,
            Err(e) => {
                tracing::warn!("registries: {e}; only plain HTTP mirrors can be used");
                roots_from(registry.extra_ca.clone())
            }
        };
        let client = Client::new(registry, roots).map_err(|e| failed("registry")(e.to_string()))?;
        Ok(Self {
            store: Arc::new(store),
            layers: Arc::new(layers),
            client: Arc::new(client),
        })
    }
}

/// The node: everything a debug container needs.
#[derive(Debug)]
pub struct Node {
    pub(super) runtime: Runtime,
    pub(super) store: Arc<Store>,
    pub(super) layers: Arc<Layers>,
    pub(super) overlay: Overlay,
    client: Arc<Client>,
    records: Records,
    pub(super) table: Table,
    pub(super) watcher: Watcher,
    pub(super) cri_exits: Arc<OnceLock<Weak<nok_cri::containers::Containers>>>,
    pulls: Semaphore,
}

fn failed(context: &str) -> impl FnOnce(String) -> ContainerError + '_ {
    move |e| ContainerError::Failed(format!("{context}: {e}"))
}

fn run_error(e: RunError) -> ContainerError {
    match e {
        RunError::Exists(id) => ContainerError::Exists(id),
        RunError::Running(id) => ContainerError::Running(id),
        RunError::Config(e) => ContainerError::Invalid(e.to_string()),
        other => ContainerError::Failed(other.to_string()),
    }
}

impl Node {
    /// Takes the containers recovery found (WBS 2.11). Root filesystems and
    /// records no container has are removed: after a reboot,
    /// `/var/lib/nok/containers` still has them. Blocks.
    pub fn start(
        runtime: Runtime,
        found: Vec<Recovered>,
        images: ImageParts,
        policy: &Policy,
    ) -> Result<Arc<Self>, ContainerError> {
        let ImageParts {
            store,
            layers,
            client,
        } = images;
        let table: Table = Arc::default();
        let watched = Arc::clone(&table);
        let watching = runtime.clone();
        let cri_exits = Arc::<OnceLock<Weak<nok_cri::containers::Containers>>>::default();
        let report = Arc::clone(&cri_exits);
        let watcher = Watcher::start(move |id| {
            ended(&watching, &watched, id);
            if let Some(store) = report.get().and_then(Weak::upgrade) {
                store.container_exited(id);
            }
        })
        .map_err(|e| failed("watch thread")(e.to_string()))?;
        let node = Arc::new(Self {
            runtime,
            store,
            layers,
            overlay: Overlay::new(snapshot::ROOT),
            client,
            records: Records::new(super::record::DIR),
            table,
            watcher,
            cri_exits,
            pulls: Semaphore::new(MAX_PULLS),
        });
        node.take(found, policy);
        node.sweep();
        Ok(node)
    }

    /// Watches the containers found after a restart; those that ended are
    /// listed until removed.
    fn take(&self, found: Vec<Recovered>, policy: &Policy) {
        let mut table = lock(&self.table);
        for Recovered {
            container,
            record,
            cri,
            log,
        } in found
        {
            let id = container.id().to_owned();
            if cri
                && self.runtime.status(&container) != Status::Stopped
                && let Err(error) = super::cri::verify_apparmor(&self.runtime, &container, policy)
            {
                tracing::error!("container {id}: AppArmor recovery: {error}");
            }
            if let Some(pidfd) = container.pidfd()
                && container.exit().is_none()
                && let Err(e) = self.watcher.watch(&id, pidfd)
            {
                tracing::error!("container {id}: cannot watch it: {e}");
            }
            table.insert(
                id,
                Entry {
                    container,
                    record,
                    cri,
                    local_pid_init: None,
                    log,
                },
            );
        }
    }

    fn sweep(&self) {
        let table = lock(&self.table);
        let known = |id: &str| table.contains_key(id);
        if let Ok(entries) = fs::read_dir(snapshot::ROOT) {
            for name in entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
            {
                if !known(&name) {
                    match self.overlay.remove(&name) {
                        Ok(()) => tracing::info!("removed the root filesystem of {name}"),
                        Err(e) => tracing::warn!("root filesystem of {name}: {e}"),
                    }
                }
            }
        }
        for id in self.records.ids() {
            if !known(&id) {
                let _ = self.records.remove(&id);
            }
        }
    }

    /// The image's config and lowerdirs, unpacking what is missing.
    fn image(&self, image: &Reference) -> Result<(ImageConfig, Vec<PathBuf>), ContainerError> {
        let record = self
            .store
            .get_ref(image)
            .map_err(|e| failed("image store")(e.to_string()))?
            .ok_or_else(|| ContainerError::NoImage(image.to_string()))?;
        let bytes = read_blob(
            &self.store,
            &record.config,
            nok_image::limits::MAX_CONFIG as u64,
        )
        .map_err(|e| failed("image config")(e.to_string()))?;
        let config = parse_config(&bytes).map_err(|e| failed("image config")(e.to_string()))?;
        let lowers = self
            .layers
            .unpack_image(&self.store, &record)
            .map_err(|e| failed("layers")(e.to_string()))?;
        Ok((config, lowers))
    }

    fn run_blocking(&self, spec: &RunSpec) -> Result<u32, ContainerError> {
        {
            let table = lock(&self.table);
            if table.contains_key(&spec.id) {
                return Err(ContainerError::Exists(spec.id.clone()));
            }
            if table.values().filter(|e| e.record.is_some()).count() >= MAX_CONTAINERS {
                return Err(ContainerError::Exhausted(format!(
                    "at most {MAX_CONTAINERS} debug containers; remove some"
                )));
            }
        }
        let id = spec.id.as_str();
        let (image, rootfs) = {
            // Until the root filesystem records its layers.
            let _preparing = self.store.gc_lock().blocking_read();
            let (image, lowers) = self.image(&spec.image)?;
            let rootfs = self
                .overlay
                .prepare(id, &lowers)
                .map_err(|e| failed("root filesystem")(e.to_string()))?;
            (image, rootfs)
        };
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let undo = |error: ContainerError| {
            let _ = self.records.remove(id);
            let _ = self.overlay.remove(id);
            error
        };
        let config =
            spec::config(spec, &image.config, &rootfs.to_string_lossy(), cpus).map_err(undo)?;
        let record = Record::new(
            spec.image.to_string(),
            config.process.args.clone(),
            spec.network,
        );
        // Before the container: a restarted nokd shows what it runs.
        self.records
            .write(id, &record)
            .map_err(|e| undo(failed("record")(e.to_string())))?;
        // A log left by an earlier container with this ID is not this one's.
        logs::remove(id);
        let (stdio, pipes) = logs::pipes().map_err(undo)?;
        let mut container = self
            .runtime
            .create(id, &config, stdio)
            .map_err(|e| undo(run_error(e)))?;
        let started = logs::start(&self.runtime, &mut container, pipes)
            .and_then(|()| self.runtime.start(&mut container).map_err(run_error));
        if let Err(e) = started {
            let _ = self.runtime.kill(&container, Signal::KILL);
            let _ = self.runtime.wait(&mut container);
            let _ = self.runtime.delete(container);
            logs::remove(id);
            return Err(undo(e));
        }
        let pid = container.pid().as_raw_nonzero().get().unsigned_abs();
        let mut table = lock(&self.table);
        if let Some(pidfd) = container.pidfd()
            && let Err(e) = self.watcher.watch(id, pidfd)
        {
            tracing::error!("container {id}: cannot watch it: {e}");
        }
        let record = Some(record);
        table.insert(
            id.to_owned(),
            Entry {
                container,
                record,
                cri: false,
                local_pid_init: None,
                log: None,
            },
        );
        Ok(pid)
    }

    fn remove_blocking(&self, id: &str) -> Result<(), ContainerError> {
        let mut table = lock(&self.table);
        let entry = debug_entry(&table, id)?;
        if self.runtime.status(&entry.container) != Status::Stopped {
            return Err(ContainerError::Running(id.to_owned()));
        }
        let Some(entry) = table.remove(id) else {
            return Err(ContainerError::NotFound(id.to_owned()));
        };
        // The state file stays if this fails: a restarted nokd finds it.
        self.runtime.delete(entry.container).map_err(run_error)?;
        drop(table);
        if let Err(e) = self.overlay.remove(id) {
            tracing::warn!("container {id}: root filesystem: {e}");
        }
        if let Err(e) = self.records.remove(id) {
            tracing::warn!("container {id}: record: {e}");
        }
        logs::remove(id);
        Ok(())
    }

    /// The log of `id`, and whether its process may still write to it.
    fn log(&self, id: &str) -> Result<(PathBuf, bool), ContainerError> {
        let table = lock(&self.table);
        let entry = debug_entry(&table, id)?;
        let path = entry
            .container
            .log_path()
            .map(PathBuf::from)
            .ok_or_else(|| {
                ContainerError::NotFound(format!("{id} has no log (made before WBS 2.12)"))
            })?;
        let running = self.runtime.status(&entry.container) != Status::Stopped;
        Ok((path, running))
    }

    /// SIGKILL if `id` is still the same process and has not ended.
    fn kill_if_running(&self, id: &str, process: (u32, u64)) {
        let table = lock(&self.table);
        let Some(entry) = table.get(id) else {
            return;
        };
        let c = &entry.container;
        let same = (
            c.pid().as_raw_nonzero().get().unsigned_abs(),
            c.start_time(),
        ) == process;
        if same && self.runtime.status(c) != Status::Stopped {
            tracing::info!("container {id}: did not stop in time, killing it");
            if let Err(e) = self.runtime.kill(c, Signal::KILL) {
                tracing::warn!("container {id}: {e}");
            }
        }
    }
}

/// Called with the table locked, by the watcher or the debug list fallback.
fn collect_exit(runtime: &Runtime, id: &str, container: &mut Container) {
    // A late watcher notification may be for a container already collected
    // or removed and recreated. Never wait for a process that still runs.
    if container.exit().is_some() || runtime.status(container) != Status::Stopped {
        return;
    }
    match runtime.wait(container) {
        Ok(exit) if container.oom_killed() => {
            tracing::info!("container {id}: ended, {exit} (out of memory)");
        }
        Ok(exit) => tracing::info!("container {id}: ended, {exit}"),
        Err(e) => tracing::error!("container {id}: {e}"),
    }
}

/// Called by the watch thread when the process of `id` ended.
fn ended(runtime: &Runtime, table: &Table, id: &str) {
    let mut table = lock(table);
    if let Some(entry) = table.get_mut(id) {
        collect_exit(runtime, id, &mut entry.container);
    }
}

fn info(id: &str, entry: &Entry) -> Info {
    // Publish the status and exit from one recorded snapshot. The watcher
    // may not yet have collected an exit even if the pidfd is readable.
    let state = entry.container.state();
    let (image, command, network) = match &entry.record {
        Some(r) => (r.image.clone(), r.command.clone(), r.network),
        None => Default::default(),
    };
    Info {
        id: id.to_owned(),
        image,
        status: state.status,
        pid: state.pid,
        created: state.created,
        started: state.started,
        finished: state.finished,
        exit: state.exit,
        oom_killed: state.oom_killed,
        command,
        network,
    }
}

/// Runs blocking work of the node in a blocking thread.
async fn blocking<T: Send + 'static>(
    node: &Arc<Node>,
    work: impl FnOnce(&Node) -> Result<T, ContainerError> + Send + 'static,
) -> Result<T, ContainerError> {
    let node = Arc::clone(node);
    tokio::task::spawn_blocking(move || work(&node))
        .await
        .map_err(|e| ContainerError::Failed(e.to_string()))?
}

/// The service holds the node by `Arc`, which this wraps.
#[derive(Debug, Clone)]
pub struct Shared(pub Arc<Node>);

#[tonic::async_trait]
impl Containers for Shared {
    async fn pull(&self, image: Reference) -> Result<Pulled, ContainerError> {
        let node = &self.0;
        let _permit = node
            .pulls
            .acquire()
            .await
            .map_err(|e| ContainerError::Failed(e.to_string()))?;
        // Until the layers are unpacked: nothing pulled may be collected.
        let _pulling = node.store.gc_lock().read().await;
        let wanted = Wanted::host();
        let record = node
            .client
            .pull(&image, &node.store, &wanted, None)
            .await
            .map_err(|e| ContainerError::Failed(format!("pull {image}: {e}")))?;
        let digest = record.manifest.to_string();
        let name = record.reference.clone();
        blocking(node, move |node| {
            node.layers
                .unpack_image(&node.store, &record)
                .map_err(|e| ContainerError::Failed(format!("unpack {}: {e}", record.reference)))
        })
        .await?;
        Ok(Pulled {
            image: name,
            digest,
        })
    }

    async fn run(&self, spec: RunSpec) -> Result<u32, ContainerError> {
        blocking(&self.0, move |node| node.run_blocking(&spec)).await
    }

    async fn list(&self) -> Vec<Info> {
        let node = &self.0;
        // Collect pending exits if the watcher is delayed or could not
        // register a pidfd. Adopted containers may have to ask the vault.
        match blocking(node, |node| {
            let mut table = lock(&node.table);
            Ok(table
                .iter_mut()
                .filter(|(_, entry)| !entry.cri)
                .map(|(id, entry)| {
                    collect_exit(&node.runtime, id, &mut entry.container);
                    info(id, entry)
                })
                .collect())
        })
        .await
        {
            Ok(containers) => containers,
            Err(e) => {
                tracing::error!("container list: {e}");
                let table = lock(&node.table);
                table
                    .iter()
                    .filter(|(_, entry)| !entry.cri)
                    .map(|(id, entry)| info(id, entry))
                    .collect()
            }
        }
    }

    async fn stop(&self, id: &str, timeout: Duration) -> Result<(), ContainerError> {
        let node = &self.0;
        let process = {
            let table = lock(&node.table);
            let entry = debug_entry(&table, id)?;
            let c = &entry.container;
            if node.runtime.status(c) == Status::Stopped {
                return Ok(());
            }
            match node.runtime.kill(c, Signal::TERM) {
                Ok(()) | Err(RunError::Ended(_)) => {}
                Err(e) => return Err(run_error(e)),
            }
            (
                c.pid().as_raw_nonzero().get().unsigned_abs(),
                c.start_time(),
            )
        };
        let node = Arc::clone(node);
        let id = id.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let _ = tokio::task::spawn_blocking(move || node.kill_if_running(&id, process)).await;
        });
        Ok(())
    }

    async fn remove(&self, id: &str) -> Result<(), ContainerError> {
        let id = id.to_owned();
        blocking(&self.0, move |node| node.remove_blocking(&id)).await
    }

    async fn log(&self, id: &str) -> Result<(PathBuf, bool), ContainerError> {
        self.0.log(id)
    }
}
