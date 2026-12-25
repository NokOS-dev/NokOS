//! NRI-specific ordering around the existing CRI stores.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::Runtime;
use crate::nri::{Event, Hook, Nri, attempt};
use crate::sandbox::record::{Record, SandboxState};
use crate::v1::{ContainerConfig, PodSandboxConfig};
use tonic::Status;

#[derive(Debug, Default)]
struct Locks<K>(Mutex<BTreeMap<K, Weak<AsyncMutex<()>>>>);

impl<K: Ord> Locks<K> {
    async fn take(&self, key: K) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(|error| error.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            let entry = locks.entry(key).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let lock = Arc::new(AsyncMutex::new(()));
                *entry = Arc::downgrade(&lock);
                lock
            })
        };
        lock.lock_owned().await
    }
}

#[derive(Debug, Default)]
struct PodStops {
    stopping: BTreeSet<String>,
    notified: BTreeSet<String>,
}

#[derive(Debug)]
pub(super) struct Lifecycle {
    nri: Arc<Nri>,
    pods: Arc<crate::sandbox::Pods>,
    containers: Arc<crate::containers::Containers>,
    run_locks: Locks<(String, String, String, u32)>,
    pod_locks: Locks<String>,
    container_locks: Locks<String>,
    pod_stops: Mutex<PodStops>,
}

impl Runtime {
    /// Activates the approved NRI lifecycle for this CRI service.
    pub fn with_nri(mut self, nri: Arc<Nri>) -> Self {
        self.containers.enable_nri(Arc::clone(&nri));
        self.nri = Some(Arc::new(Lifecycle {
            nri,
            pods: Arc::clone(&self.pods),
            containers: Arc::clone(&self.containers),
            run_locks: Locks::default(),
            pod_locks: Locks::default(),
            container_locks: Locks::default(),
            pod_stops: Mutex::default(),
        }));
        self
    }
}

impl Lifecycle {
    pub(super) async fn run(
        self: &Arc<Self>,
        config: PodSandboxConfig,
        handler: String,
    ) -> Result<String, Status> {
        let lifecycle = Arc::clone(self);
        attempt::run(Arc::clone(&self.nri), move |attempt| async move {
            let metadata = config
                .metadata
                .as_ref()
                .ok_or_else(|| Status::invalid_argument("no sandbox metadata"))?;
            let _pod = lifecycle
                .run_locks
                .take((
                    metadata.namespace.clone(),
                    metadata.name.clone(),
                    metadata.uid.clone(),
                    metadata.attempt,
                ))
                .await;
            lifecycle
                .pods
                .run_attempt(&config, &handler, Some(&attempt))
                .await
        })
        .await
    }

    pub(super) async fn create(
        self: &Arc<Self>,
        sandbox_id: String,
        config: ContainerConfig,
        sandbox_config: Option<PodSandboxConfig>,
    ) -> Result<String, Status> {
        // A Run hook can disclose a pending ID. Fail that request before it
        // tries to enter the registration boundary or waits for the hook.
        let pod = self.ready_pod(&sandbox_id)?;
        let lifecycle = Arc::clone(self);
        attempt::run(Arc::clone(&self.nri), move |attempt| async move {
            let _pod = lifecycle.pod_locks.take(pod.id.clone()).await;
            lifecycle.ready_pod(&pod.id)?;
            lifecycle
                .containers
                .create_attempt(&pod.id, &config, sandbox_config.as_ref(), Some(&attempt))
                .await
        })
        .await
    }

    pub(super) async fn start(self: &Arc<Self>, id: String) -> Result<(), Status> {
        let id = self.containers.resolve(&id)?;
        let pod = self.ready_pod(&self.containers.record(&id)?.sandbox_id)?;
        let lifecycle = Arc::clone(self);
        attempt::run(Arc::clone(&self.nri), move |attempt| async move {
            let _pod = lifecycle.pod_locks.take(pod.id.clone()).await;
            lifecycle.ready_pod(&pod.id)?;
            let _container = lifecycle.container_locks.take(id.clone()).await;
            attempt.check_cancelled()?;
            lifecycle.containers.start(&id).await
        })
        .await
    }

    fn ready_pod(&self, id: &str) -> Result<Record, Status> {
        let pod = self.pods.status(id)?;
        if pod.state != SandboxState::Ready
            || self
                .pod_stops
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .stopping
                .contains(&pod.id)
        {
            return Err(Status::failed_precondition(
                "sandbox is stopping or stopped",
            ));
        }
        Ok(pod)
    }

    pub(super) async fn stop_container(
        self: &Arc<Self>,
        id: String,
        grace: std::time::Duration,
    ) -> Result<(), Status> {
        let lifecycle = Arc::clone(self);
        tokio::spawn(async move {
            let id = match lifecycle.containers.resolve(&id) {
                Ok(id) => id,
                Err(error) if error.code() == tonic::Code::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            let _container = lifecycle.container_locks.take(id.clone()).await;
            lifecycle.containers.stop(&id, grace).await
        })
        .await
        .map_err(task_error)?
    }

    pub(super) async fn remove_container(self: &Arc<Self>, id: String) -> Result<(), Status> {
        let lifecycle = Arc::clone(self);
        tokio::spawn(async move { lifecycle.remove_one(&id).await })
            .await
            .map_err(task_error)?
    }

    async fn remove_one(&self, id: &str) -> Result<(), Status> {
        let Ok(id) = self.containers.resolve(id) else {
            return Ok(());
        };
        let _container = self.container_locks.take(id.clone()).await;
        self.containers.remove(&id).await
    }

    pub(super) async fn stop_pod(self: &Arc<Self>, id: String, remove: bool) -> Result<(), Status> {
        let lifecycle = Arc::clone(self);
        tokio::spawn(async move {
            let Ok(record) = lifecycle.pods.status(&id) else {
                return Ok(());
            };
            let _pod = lifecycle.pod_locks.take(record.id.clone()).await;
            let Ok(record) = lifecycle.pods.status(&record.id) else {
                return Ok(());
            };
            lifecycle.stop_one_pod(&record).await?;
            if remove {
                for container in lifecycle.containers.of_sandbox(&record.id) {
                    lifecycle.remove_one(&container).await?;
                }
                lifecycle
                    .pods
                    .remove_with_nri(&record.id, Some(&lifecycle.nri))
                    .await?;
                let mut stops = lifecycle
                    .pod_stops
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                stops.stopping.remove(&record.id);
                stops.notified.remove(&record.id);
            }
            Ok(())
        })
        .await
        .map_err(task_error)?
    }

    async fn stop_one_pod(&self, record: &Record) -> Result<(), Status> {
        if record.state == SandboxState::NotReady {
            return Ok(());
        }
        self.pod_stops
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .stopping
            .insert(record.id.clone());
        for container in self.containers.of_sandbox(&record.id) {
            let _container = self.container_locks.take(container.clone()).await;
            match self
                .containers
                .stop(&container, std::time::Duration::ZERO)
                .await
            {
                Err(error) if error.code() != tonic::Code::NotFound => return Err(error),
                _ => {}
            }
        }
        let notify = self
            .pod_stops
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .notified
            .insert(record.id.clone());
        if notify
            && let Some(replies) = self.nri.publish(|| Some(Event::pod(Hook::StopPod, record)))
        {
            let _ = replies.finish(false).await;
        }
        self.pods.stop(&record.id).await
    }
}

fn task_error(error: tokio::task::JoinError) -> Status {
    Status::internal(format!("CRI lifecycle task failed: {error}"))
}
