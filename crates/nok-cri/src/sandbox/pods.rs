//! The sandboxes nokd knows: records in memory and on disk, namespaces
//! through a [`Backend`].

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use nok_runtime::cgroup::Stats;
use nok_runtime::sandbox::SandboxSpec;
use tonic::Status;

use super::convert::convert;
use super::record::{self, Mode, Record, SandboxState};
use crate::network::{NoNetwork, PodAttachment, PodNetwork};
use crate::nri::{Event, Hook, Nri, attempt::Attempt};
use crate::streaming::portforward::Connect;
use crate::v1::{PodSandbox, PodSandboxConfig, PodSandboxFilter};

#[path = "pod_metrics.rs"]
mod pod_metrics;

/// Creates and removes the namespaces of sandboxes. Blocking.
pub trait Backend: Send + Sync + 'static {
    /// Creates the sandbox directory `<root>/<id>` and its namespaces.
    fn create(&self, id: &str, spec: &SandboxSpec) -> Result<(), String>;
    /// Removes the namespaces and the directory; a missing one is fine.
    fn remove(&self, id: &str) -> Result<(), String>;
    /// Reads the statistics of the dedicated Pod cgroup, using its absolute
    /// cgroupfs path (relative to the cgroup filesystem root).
    fn stats(&self, _parent: &str) -> Result<Stats, String> {
        Err("this host cannot read Pod cgroups".to_owned())
    }
    /// Reads observations for a dedicated Pod cgroup.
    fn metric_stats(
        &self,
        _parent: &str,
    ) -> Result<Option<nok_runtime::cgroup::metrics::PodMetricStats>, String> {
        Ok(None)
    }
    /// Connects to `port` on 127.0.0.1 in the sandbox's network
    /// (`PortForward`, WBS 3.11). Blocks.
    fn connect(&self, id: &str, port: u16) -> Result<std::net::TcpStream, String> {
        let _ = (id, port);
        Err("this host cannot reach Pod ports".to_owned())
    }
}

/// The Linux backend: the helper's sandbox mode.
#[cfg(target_os = "linux")]
impl Backend for nok_runtime::Sandboxes {
    fn create(&self, id: &str, spec: &SandboxSpec) -> Result<(), String> {
        nok_runtime::Sandboxes::create(self, id, spec).map_err(|e| e.to_string())
    }

    fn remove(&self, id: &str) -> Result<(), String> {
        nok_runtime::Sandboxes::remove(self, id).map_err(|e| e.to_string())
    }

    fn stats(&self, parent: &str) -> Result<Stats, String> {
        // Never read the root cgroup or a path outside the cgroup filesystem.
        if parent.is_empty() || !super::convert::valid_cgroup_parent(parent) {
            return Err(format!("invalid Pod cgroup parent {parent:?}"));
        }
        let path = Path::new(nok_runtime::CGROUP_ROOT).join(parent.trim_start_matches('/'));
        nok_runtime::cgroup::read_stats(&path).map_err(|e| e.to_string())
    }

    fn metric_stats(
        &self,
        parent: &str,
    ) -> Result<Option<nok_runtime::cgroup::metrics::PodMetricStats>, String> {
        pod_metrics::read_cgroup(parent)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    fn connect(&self, id: &str, port: u16) -> Result<std::net::TcpStream, String> {
        nok_runtime::Sandboxes::connect(self, id, port).map_err(|e| e.to_string())
    }
}

/// For hosts that cannot make sandboxes (tests outside Linux, crictl tests
/// without root): every create fails.
#[derive(Debug, Default)]
pub struct NoSandboxes;

impl Backend for NoSandboxes {
    fn create(&self, _id: &str, _spec: &SandboxSpec) -> Result<(), String> {
        Err("this host cannot create sandboxes".to_owned())
    }

    fn remove(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
}

pub struct Pods {
    root: PathBuf,
    backend: Arc<dyn Backend>,
    network: Arc<dyn PodNetwork>,
    network_metrics: Option<Arc<pod_metrics::NetworkProvider>>,
    /// What the last readiness check found, to log only changes.
    network_ready: AtomicBool,
    records: Mutex<BTreeMap<String, Record>>,
    pending: Vec<Record>,
}

impl std::fmt::Debug for Pods {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pods").field("root", &self.root).finish()
    }
}

impl Pods {
    /// Finds the sandboxes of an earlier nokd under `root` and removes the
    /// ones it left without a record.
    pub fn open(root: impl Into<PathBuf>, backend: Arc<dyn Backend>) -> io::Result<Self> {
        let root = root.into();
        let found = record::scan(&root)?;
        for id in &found.orphans {
            match backend.remove(id) {
                Ok(()) => tracing::info!("removed sandbox {id}, which had no record"),
                Err(e) => tracing::warn!("cannot remove sandbox {id} without a record: {e}"),
            }
        }
        if !found.records.is_empty() {
            tracing::info!("{} sandboxes found", found.records.len());
        }
        let records = found
            .records
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        Ok(Self {
            root,
            backend,
            network: Arc::new(NoNetwork),
            network_metrics: None,
            network_ready: AtomicBool::new(false),
            records: Mutex::new(records),
            pending: found.pending,
        })
    }

    /// Gives Pod-network sandboxes their network from `network`.
    pub fn with_network(mut self, network: Arc<dyn PodNetwork>) -> Self {
        self.network = network;
        self
    }

    /// Cleans interrupted NRI admissions after the CNI backend is attached.
    pub async fn recover_pending(&self) {
        for record in &self.pending {
            self.undo_run(
                &record.attachment(&self.root),
                record.network == Mode::Pod,
                true,
            )
            .await;
        }
    }

    /// Whether Pods can get a network now. Changes are logged.
    pub async fn network_ready(&self) -> bool {
        let found = self.network.ready().await;
        let ready = found.is_ok();
        if self.network_ready.swap(ready, Ordering::Relaxed) != ready {
            match found {
                Ok(()) => tracing::info!("Pod network ready"),
                Err(e) => tracing::warn!("Pod network not ready: {e}"),
            }
        }
        ready
    }

    fn records(&self) -> MutexGuard<'_, BTreeMap<String, Record>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn run(&self, config: &PodSandboxConfig, handler: &str) -> Result<String, Status> {
        self.run_attempt(config, handler, None).await
    }

    pub(crate) async fn run_attempt(
        &self,
        config: &PodSandboxConfig,
        handler: &str,
        attempt: Option<&Attempt>,
    ) -> Result<String, Status> {
        let (spec, mut record) =
            convert(config, handler).map_err(|e| Status::invalid_argument(e.to_string()))?;
        if let Some(old) = self.records().values().find(|r| r.same_pod(&record)) {
            return Err(Status::already_exists(format!(
                "sandbox {} already runs this Pod attempt",
                old.id
            )));
        }
        record.id = new_id().map_err(|e| Status::internal(format!("sandbox ID: {e}")))?;
        record.created_at = now();
        if let Some(attempt) = attempt {
            attempt.check(Event::pod(Hook::RunPod, &record)).await?;
        }
        let backend = Arc::clone(&self.backend);
        let id = record.id.clone();
        blocking(move || backend.create(&id, &spec)).await?;
        let attachment = record.attachment(&self.root);
        if let Some(attempt) = attempt
            && let Err(error) = attempt.check_cancelled().and_then(|()| {
                record
                    .stage(&self.root)
                    .map_err(|error| Status::internal(format!("stage sandbox: {error}")))
            })
        {
            self.undo_run(&attachment, false, true).await;
            return Err(error);
        }
        if record.network == Mode::Pod {
            match self.network.set_up(&attachment).await {
                Ok(ips) => record.ips = ips.iter().map(ToString::to_string).collect(),
                Err(e) => {
                    // A failed ADD may leave parts behind; DEL removes them.
                    self.undo_run(&attachment, true, attempt.is_some()).await;
                    return Err(Status::internal(format!(
                        "network of sandbox {}: {e}",
                        record.id
                    )));
                }
            }
        }
        let save_error = |error| Status::internal(format!("save sandbox {}: {error}", record.id));
        let saved = if let Some(attempt) = attempt {
            record
                .stage(&self.root)
                .map_err(save_error)
                .and_then(|()| attempt.commit())
                .and_then(|()| record.publish(&self.root).map_err(save_error))
        } else {
            record.save(&self.root).map_err(save_error)
        };
        if let Err(error) = saved {
            self.undo_run(&attachment, record.network == Mode::Pod, attempt.is_some())
                .await;
            return Err(error);
        }
        tracing::info!(
            id = %record.id,
            pod = %format!("{}/{}", record.namespace, record.name),
            ips = ?record.ips,
            "sandbox created"
        );
        let id = record.id.clone();
        self.records().insert(id.clone(), record);
        Ok(id)
    }

    /// Takes back what a failed `run` made: the network, then the
    /// namespaces. Errors are only logged.
    async fn undo_run(&self, attachment: &PodAttachment, network: bool, staged: bool) {
        if network && let Err(e) = self.network.tear_down(attachment).await {
            tracing::warn!(id = %attachment.sandbox_id, "network not torn down: {e}");
            if staged {
                // Keep the namespace and pending attachment for the next recovery.
                return;
            }
        }
        let backend = Arc::clone(&self.backend);
        let id = attachment.sandbox_id.clone();
        if let Err(e) = blocking(move || backend.remove(&id)).await {
            tracing::warn!(id = %attachment.sandbox_id, "sandbox not removed: {}", e.message());
        }
    }

    /// Tears the network down and marks the sandbox not ready. Its
    /// containers (WBS 3.8) are stopped before. A missing sandbox is not an
    /// error; a failed teardown is, so that kubelet tries again.
    pub async fn stop(&self, id: &str) -> Result<(), Status> {
        let Some(record) = self.find(id) else {
            return Ok(());
        };
        if record.state == SandboxState::NotReady {
            return Ok(());
        }
        let id = record.id.clone();
        if record.network == Mode::Pod {
            self.network
                .tear_down(&record.attachment(&self.root))
                .await
                .map_err(|e| Status::internal(format!("network of sandbox {id}: {e}")))?;
        }
        let mut stopped = record;
        stopped.state = SandboxState::NotReady;
        stopped
            .save(&self.root)
            .map_err(|e| Status::internal(format!("save sandbox {id}: {e}")))?;
        if let Some(current) = self.records().get_mut(&id) {
            *current = stopped;
        }
        tracing::info!(%id, "sandbox stopped");
        Ok(())
    }

    /// The record of `id` (or a unique prefix), if there is one.
    fn find(&self, id: &str) -> Option<Record> {
        let records = self.records();
        let id = resolve(&records, id).ok()?;
        records.get(&id).cloned()
    }

    /// Stops the sandbox if it still runs, unpins the namespaces and forgets
    /// the sandbox. A missing sandbox is not an error.
    pub async fn remove(&self, id: &str) -> Result<(), Status> {
        self.remove_with_nri(id, None).await
    }

    pub(crate) async fn remove_with_nri(&self, id: &str, nri: Option<&Nri>) -> Result<(), Status> {
        let Ok(id) = resolve(&self.records(), id) else {
            return Ok(());
        };
        self.stop(&id).await?;
        let backend = Arc::clone(&self.backend);
        let target = id.clone();
        blocking(move || backend.remove(&target)).await?;
        if let Some(nri) = nri {
            if let Some(replies) = nri.publish(|| {
                self.records()
                    .remove(&id)
                    .map(|record| Event::pod(Hook::RemovePod, &record))
            }) {
                let _ = replies.finish(false).await;
            }
        } else {
            self.records().remove(&id);
        }
        tracing::info!(%id, "sandbox removed");
        Ok(())
    }

    pub fn status(&self, id: &str) -> Result<Record, Status> {
        let records = self.records();
        let id = resolve(&records, id)?;
        records
            .get(&id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("sandbox {id} not found")))
    }

    /// Reads the recorded Pod cgroup without blocking the async executor.
    /// An empty parent means that the containers use the shared default
    /// hierarchy, so there is no dedicated Pod cgroup to measure.
    pub(crate) async fn stats(&self, record: &Record) -> Result<Option<(Stats, i64)>, Status> {
        if record.cgroup_parent.is_empty() {
            return Ok(None);
        }
        let backend = Arc::clone(&self.backend);
        let parent = record.cgroup_parent.clone();
        let id = record.id.clone();
        blocking(move || {
            let stats = backend
                .stats(&parent)
                .map_err(|e| format!("sandbox {id} cgroup {parent}: {e}"))?;
            let timestamp = now();
            if timestamp <= 0 {
                return Err("system clock is before the Unix epoch".to_owned());
            }
            Ok(Some((stats, timestamp)))
        })
        .await
    }

    pub fn list(&self, filter: Option<&PodSandboxFilter>) -> Vec<PodSandbox> {
        self.records()
            .values()
            .filter(|r| filter.is_none_or(|f| matches(r, f)))
            .map(Record::to_cri)
            .collect()
    }

    /// The sandbox directory root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The full ID of ready sandbox `id` and a way to connect to its ports
    /// (`PortForward`). The connection blocks.
    pub fn connector(&self, id: &str) -> Result<(String, Connect), Status> {
        let record = self.status(id)?;
        if record.state != SandboxState::Ready {
            return Err(Status::failed_precondition(format!(
                "sandbox {} is not ready",
                record.id
            )));
        }
        let backend = Arc::clone(&self.backend);
        let target = record.id.clone();
        let connect: Connect = Arc::new(move |port| backend.connect(&target, port));
        Ok((record.id, connect))
    }
}

/// The full ID for `id`, which may be a unique prefix (as crictl allows).
fn resolve(records: &BTreeMap<String, Record>, id: &str) -> Result<String, Status> {
    if id.is_empty() {
        return Err(Status::invalid_argument("no sandbox ID"));
    }
    if records.contains_key(id) {
        return Ok(id.to_owned());
    }
    let mut found = records.keys().filter(|key| key.starts_with(id));
    match (found.next(), found.next()) {
        (Some(key), None) => Ok(key.clone()),
        (Some(_), Some(_)) => Err(Status::invalid_argument(format!(
            "sandbox ID prefix {id} is ambiguous"
        ))),
        (None, _) => Err(Status::not_found(format!("sandbox {id} not found"))),
    }
}

fn matches(record: &Record, filter: &PodSandboxFilter) -> bool {
    (filter.id.is_empty() || record.id.starts_with(&filter.id))
        && filter
            .state
            .as_ref()
            .is_none_or(|s| s.state == record.state.to_cri())
        && filter
            .label_selector
            .iter()
            .all(|(key, value)| record.labels.get(key) == Some(value))
}

async fn blocking<T, F>(work: F) -> Result<T, Status>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(Status::internal(e)),
        Err(e) => Err(Status::internal(format!("sandbox task: {e}"))),
    }
}

/// 64 random hex digits, as other runtimes use.
pub(crate) fn new_id() -> io::Result<String> {
    let mut raw = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "pods_tests.rs"]
mod tests;
