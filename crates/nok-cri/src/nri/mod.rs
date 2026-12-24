//! The opt-in NRI lifecycle service (ADR-024).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nok_config::nri::{Nri as Settings, Plugin};
use tokio::sync::{
    OwnedRwLockReadGuard, OwnedSemaphorePermit, RwLock, Semaphore, mpsc, oneshot, watch,
};
use tokio::time::Instant;
use tonic::Status;

#[allow(clippy::all, dead_code, missing_debug_implementations)]
pub(crate) mod api {
    include!("../generated/nri.pkg.api.v1alpha1.rs");
}
pub(crate) mod attempt;
mod mux;
mod protocol;
mod transport;

pub(crate) use protocol::{Event, Hook};
pub use transport::{SOCKET, serve};

use protocol::{CallError, HOOK, SYNC};

const QUEUE_ITEMS: usize = 256;
const QUEUE_BYTES: usize = 4 << 20;
const ADMISSION_WAIT: Duration = Duration::from_secs(7);

#[derive(Debug)]
pub struct Nri {
    approved: Settings,
    // Writers synchronize a registering plugin. Readers span admission
    // through publication, so the candidate sees a creation exactly once.
    admission: Arc<RwLock<()>>,
    peers: Mutex<BTreeMap<String, Peer>>,
}

#[derive(Debug)]
struct Peer {
    connection: u64,
    name: String,
    required: bool,
    mask: i32,
    active: bool,
    queue: Option<mpsc::Sender<Delivery>>,
    bytes: Arc<Semaphore>,
    close: watch::Sender<bool>,
}

#[derive(Debug)]
struct Delivery {
    event: Arc<Event>,
    deadline: Instant,
    result: Option<oneshot::Sender<Result<(), CallError>>>,
    previous: Option<oneshot::Receiver<()>>,
    // Dropping the sender lets the next active index proceed, even on failure.
    _next: Option<oneshot::Sender<()>>,
    _bytes: OwnedSemaphorePermit,
}

#[derive(Debug)]
pub(crate) struct Replies(Vec<(bool, oneshot::Receiver<Result<(), CallError>>)>);

impl Replies {
    pub(crate) async fn finish(self, admission: bool) -> Result<(), Status> {
        let mut failure = None;
        for (required, result) in self.0 {
            let result = result.await.unwrap_or(Err(CallError::Disconnected));
            if let Err(error) = result {
                tracing::warn!(%error, "NRI lifecycle callback failed");
                if admission && failure.is_none() {
                    failure = match error {
                        CallError::Rejected | CallError::Mutation => {
                            Some(Status::failed_precondition(error.to_string()))
                        }
                        _ if required => Some(Status::unavailable(error.to_string())),
                        _ => None,
                    };
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

impl Nri {
    pub fn new(approved: Settings) -> Arc<Self> {
        Arc::new(Self {
            approved,
            admission: Arc::new(RwLock::new(())),
            peers: Mutex::default(),
        })
    }

    fn peers(&self) -> MutexGuard<'_, BTreeMap<String, Peer>> {
        self.peers.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) async fn admission(&self) -> Result<OwnedRwLockReadGuard<()>, Status> {
        tokio::time::timeout(ADMISSION_WAIT, Arc::clone(&self.admission).read_owned())
            .await
            .map_err(|_| Status::unavailable("NRI synchronization is busy"))
    }

    fn missing_required(&self, peers: &BTreeMap<String, Peer>) -> Option<&Plugin> {
        self.approved.plugins().iter().find_map(|(index, plugin)| {
            (plugin.required
                && !peers
                    .get(index)
                    .is_some_and(|peer| peer.active && !*peer.close.borrow()))
            .then_some(plugin)
        })
    }

    pub(crate) async fn admit(&self, event: Event) -> Result<(), Status> {
        let replies = {
            let mut peers = self.peers();
            if let Some(plugin) = self.missing_required(&peers) {
                return Err(Status::unavailable(format!(
                    "required NRI plugin {}-{} is not active",
                    plugin.index, plugin.name
                )));
            }
            Self::enqueue(&mut peers, event)
        };
        replies.finish(true).await?;
        self.required()
    }

    fn required(&self) -> Result<(), Status> {
        if let Some(plugin) = self.missing_required(&self.peers()) {
            return Err(Status::unavailable(format!(
                "required NRI plugin {}-{} is not active",
                plugin.index, plugin.name
            )));
        }
        Ok(())
    }

    /// Publishes a record transition and its callback in the same order as
    /// the snapshot. The closure is synchronous and never waits on a plugin.
    pub(crate) fn publish(&self, transition: impl FnOnce() -> Option<Event>) -> Option<Replies> {
        let mut peers = self.peers();
        transition().map(|event| Self::enqueue(&mut peers, event))
    }

    fn enqueue(peers: &mut BTreeMap<String, Peer>, event: Event) -> Replies {
        let size = event.size().max(1);
        let event = Arc::new(event);
        let now = Instant::now();
        let mut replies = Vec::new();
        let mut previous = None;
        for (index, peer) in peers {
            if peer.mask & event.hook.bit() == 0 || *peer.close.borrow() {
                continue;
            }
            let Some(queue) = &peer.queue else { continue };
            let capacity = queue.try_reserve();
            let bytes = u32::try_from(size)
                .ok()
                .and_then(|size| Arc::clone(&peer.bytes).try_acquire_many_owned(size).ok());
            let (result, waited) = oneshot::channel();
            if let (Ok(capacity), Some(bytes)) = (capacity, bytes) {
                let (prior, next) = if peer.active {
                    let (done, after) = oneshot::channel();
                    (previous.replace(after), Some(done))
                } else {
                    (None, None)
                };
                capacity.send(Delivery {
                    event: Arc::clone(&event),
                    deadline: now + if peer.active { HOOK } else { SYNC },
                    result: peer.active.then_some(result),
                    previous: prior,
                    _next: next,
                    _bytes: bytes,
                });
            } else {
                drop(result);
                tracing::warn!(%index, name = %peer.name, "NRI plugin queue exceeded its limit");
                let _ = peer.close.send(true);
            }
            if peer.active {
                replies.push((peer.required, waited));
            }
        }
        Replies(replies)
    }
}

/// Refuse bind mounts of the NRI directory, its parents, or alternate paths
/// through a symlink. Existing ancestors cover sources kubelet asks us to make.
pub(crate) fn exposes_socket(source: &std::path::Path) -> bool {
    let socket = std::path::Path::new(SOCKET);
    let directory = socket.parent().unwrap_or(socket);
    source.is_absolute()
        && source
            .ancestors()
            .find_map(|path| {
                path.canonicalize().ok().map(|resolved| {
                    let suffix = source.strip_prefix(path).unwrap_or(source);
                    let host = resolved.join(suffix);
                    directory.starts_with(&host) || host.starts_with(directory)
                })
            })
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Arc<Nri> {
        let config = nok_config::parse(
            b"version: 1\nnri: {plugins: [{name: gate, index: '00', required: true}, {name: audit, index: '10'}]}",
        ).unwrap();
        Nri::new(config.nri.unwrap())
    }

    fn peer(
        nri: &Nri,
        index: &str,
        active: bool,
    ) -> (mpsc::Receiver<Delivery>, watch::Receiver<bool>) {
        let (queue, incoming) = mpsc::channel(QUEUE_ITEMS);
        let (close, closed) = watch::channel(false);
        let config = &nri.approved.plugins()[index];
        nri.peers().insert(
            index.to_owned(),
            Peer {
                connection: 0,
                name: config.name.clone(),
                required: config.required,
                mask: Hook::RunPod.bit() | Hook::RemovePod.bit(),
                active,
                queue: Some(queue),
                bytes: Arc::new(Semaphore::new(QUEUE_BYTES)),
                close,
            },
        );
        (incoming, closed)
    }

    #[tokio::test]
    async fn required_session_and_callback_index_order() {
        let nri = setup();
        let pod = crate::sandbox::record::tests::record("pod");
        let run = || Event::pod(Hook::RunPod, &pod);
        let (mut first, _closed) = peer(&nri, "00", false);
        assert_eq!(
            nri.admit(run()).await.unwrap_err().code(),
            tonic::Code::Unavailable
        );
        nri.peers().get_mut("00").unwrap().active = true;
        let (mut second, _closed) = peer(&nri, "10", true);
        let replies = nri.publish(|| Some(run())).unwrap();
        let mut first = first.recv().await.unwrap();
        let mut second = second.recv().await.unwrap();
        assert!(first.previous.is_none());
        let mut prior = second.previous.take().unwrap();
        assert!(matches!(
            prior.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        first.result.take().unwrap().send(Ok(())).unwrap();
        drop(first);
        let _ = prior.await;
        second
            .result
            .take()
            .unwrap()
            .send(Err(CallError::Rejected))
            .unwrap();
        assert_eq!(
            replies.finish(true).await.unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
    }

    #[tokio::test]
    async fn pending_peer_is_evicted_on_queue_overflow_without_blocking_removal() {
        let nri = setup();
        let (_incoming, closed) = peer(&nri, "10", false);
        let pod = crate::sandbox::record::tests::record("pod");
        for _ in 0..=QUEUE_ITEMS {
            nri.publish(|| Some(Event::pod(Hook::RemovePod, &pod)))
                .unwrap()
                .finish(false)
                .await
                .unwrap();
        }
        assert!(*closed.borrow());
    }
}
