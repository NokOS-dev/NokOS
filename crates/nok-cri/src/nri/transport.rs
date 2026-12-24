//! Private Unix listener and one ttrpc client and server per NRI connection.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nok_config::nri::MAX_PLUGINS;
use prost::Message;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use tokio_stream::wrappers::ReceiverStream;
use ttrpc::asynchronous::transport::{Listener, Socket};
use ttrpc::asynchronous::{Client, MethodHandler, Server, Service, TtrpcContext};
use ttrpc::{Code, Request, Response};

use super::api::{ConfigureRequest, ConfigureResponse, Empty, RegisterPluginRequest};
use super::protocol::{self, CallError, HOOK, REGISTER, RUNTIME, SYNC, VERSION};
use super::{Delivery, Hook, Nri, Peer, QUEUE_BYTES, QUEUE_ITEMS, mux};
use crate::{containers::Containers, sandbox::Pods};

pub const SOCKET: &str = "/run/nok/nri/nri.sock";

#[derive(Debug, thiserror::Error)]
enum SessionError {
    #[error("NRI initialization expired")]
    Expired,
    #[error("NRI registration channel closed")]
    Unregistered,
    #[error("unsupported NRI event mask")]
    EventMask,
    #[error(transparent)]
    Rpc(#[from] CallError),
    #[error(transparent)]
    Ttrpc(#[from] ttrpc::Error),
}

/// The private directory is locked across generations. Only its owner can
/// reach a newly bound socket before the mode is narrowed to 0600.
struct Bound {
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
    listener: UnixListener,
}

impl Bound {
    async fn bind(path: &Path, uid: u32) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe NRI socket location",
            )
        };
        let parent = path.parent().ok_or_else(invalid)?;
        let ancestor = parent.parent().ok_or_else(invalid)?;
        let metadata = fs::symlink_metadata(ancestor)?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        match fs::DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let metadata = fs::symlink_metadata(parent)?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
            return Err(invalid());
        }
        let lock = OpenOptions::new().read(true).open(parent)?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == uid => {
                match tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    UnixStream::connect(path),
                )
                .await
                {
                    Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(path)?
                    }
                    Ok(Err(error)) => return Err(error),
                    Ok(Ok(_)) | Err(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            "NRI socket is active",
                        ));
                    }
                }
            }
            Ok(_) => return Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        let metadata = fs::symlink_metadata(path)?;
        let bound = Self {
            path: path.to_owned(),
            identity: (metadata.dev(), metadata.ino()),
            _lock: lock,
            listener,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(bound)
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && (m.dev(), m.ino()) == self.identity)
            && let Err(error) = fs::remove_file(&self.path)
        {
            tracing::warn!(%error, "NRI socket cleanup failed");
        }
    }
}

/// Runs after CRI state recovery. Failure to open the socket leaves required
/// plugins inactive and does not stop the CRI server.
pub async fn serve(
    nri: Arc<Nri>,
    pods: Arc<Pods>,
    containers: Arc<Containers>,
    stopping: watch::Receiver<bool>,
) -> io::Result<()> {
    if containers.nri_mount_conflict() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "a recovered CRI mount exposes the NRI socket location",
        ));
    }
    let socket = Bound::bind(Path::new(SOCKET), 0).await?;
    listen(socket, 0, nri, pods, containers, stopping).await
}

async fn listen(
    socket: Bound,
    uid: u32,
    nri: Arc<Nri>,
    pods: Arc<Pods>,
    containers: Arc<Containers>,
    mut stopping: watch::Receiver<bool>,
) -> io::Result<()> {
    tracing::info!(path = %socket.path.display(), "NRI listening");
    let session_stop = stopping.clone();
    let mut sessions = JoinSet::new();
    let mut connection = 0u64;
    let result = loop {
        tokio::select! {
            _ = stopping.wait_for(|stop| *stop) => break Ok(()),
            Some(finished) = sessions.join_next() => {
                if let Err(error) = finished {
                    tracing::error!(%error, "NRI connection task failed");
                }
            }
            accepted = socket.listener.accept() => {
                let (trunk, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => break Err(error),
                };
                if sessions.len() >= MAX_PLUGINS {
                    tracing::warn!("NRI connection limit reached");
                    continue;
                }
                let peer = trunk.peer_cred();
                if !peer.is_ok_and(|peer| peer.uid() == uid && peer.pid().is_some_and(|pid| pid > 0)) {
                    tracing::warn!("NRI refused Unix peer credentials");
                    continue;
                }
                connection += 1;
                sessions.spawn(session(
                    trunk, connection, Arc::clone(&nri), Arc::clone(&pods),
                    Arc::clone(&containers), session_stop.clone(),
                ));
            }
        }
    };
    // On listener failure shut down sessions too, even without a daemon signal.
    if result.is_err() {
        for peer in nri.peers().values() {
            let _ = peer.close.send(true);
        }
    }
    while sessions.join_next().await.is_some() {}
    result
}

struct Registration {
    nri: Arc<Nri>,
    connection: u64,
    close: watch::Sender<bool>,
    registered: Mutex<Option<oneshot::Sender<String>>>,
}

fn status(code: Code, message: &str) -> ttrpc::Error {
    ttrpc::Error::RpcStatus(ttrpc::get_status(code, message))
}

#[tonic::async_trait]
impl MethodHandler for Registration {
    async fn handler(&self, _context: TtrpcContext, request: Request) -> ttrpc::Result<Response> {
        let request = RegisterPluginRequest::decode(request.payload.as_slice())
            .map_err(|_| status(Code::INVALID_ARGUMENT, "invalid NRI registration"))?;
        if request.nri_version != VERSION {
            return Err(status(Code::FAILED_PRECONDITION, "unsupported NRI version"));
        }
        let plugin = self
            .nri
            .approved
            .plugins()
            .get(&request.plugin_idx)
            .filter(|plugin| plugin.name == request.plugin_name)
            .ok_or_else(|| status(Code::PERMISSION_DENIED, "NRI plugin is not approved"))?;
        let mut registered = self.registered.lock().unwrap_or_else(|e| e.into_inner());
        let mut peers = self.nri.peers();
        if registered.is_none() || peers.contains_key(&plugin.index) {
            return Err(status(Code::ALREADY_EXISTS, "duplicate NRI registration"));
        }
        if *self.close.borrow() {
            return Err(status(Code::UNAVAILABLE, "NRI connection closed"));
        }
        peers.insert(
            plugin.index.clone(),
            Peer {
                connection: self.connection,
                name: plugin.name.clone(),
                required: plugin.required,
                mask: 0,
                active: false,
                queue: None,
                bytes: Arc::new(Semaphore::new(QUEUE_BYTES)),
                close: self.close.clone(),
            },
        );
        if registered
            .take()
            .is_none_or(|sender| sender.send(plugin.index.clone()).is_err())
        {
            peers.remove(&plugin.index);
            return Err(status(Code::UNAVAILABLE, "NRI registration expired"));
        }
        Ok(Response {
            status: Some(ttrpc::get_status(Code::OK, "")),
            payload: Vec::new(),
        })
    }
}

struct Updates;

#[tonic::async_trait]
impl MethodHandler for Updates {
    async fn handler(&self, _context: TtrpcContext, _request: Request) -> ttrpc::Result<Response> {
        Err(status(
            Code::UNIMPLEMENTED,
            "NRI container updates are disabled",
        ))
    }
}

struct Reservation(Arc<Nri>, u64);

impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.peers().retain(|index, peer| {
            if peer.connection != self.1 {
                return true;
            }
            tracing::warn!(%index, name = %peer.name, required = peer.required, "NRI plugin disconnected");
            false
        });
    }
}

async fn session(
    trunk: UnixStream,
    connection: u64,
    nri: Arc<Nri>,
    pods: Arc<Pods>,
    containers: Arc<Containers>,
    mut stopping: watch::Receiver<bool>,
) {
    let reservation = Reservation(Arc::clone(&nri), connection);
    let (plugin, runtime, mut mux) = mux::start(trunk);
    let (registered, registration) = oneshot::channel();
    let (close, mut closed) = watch::channel(false);
    let register = Registration {
        nri: Arc::clone(&nri),
        connection,
        close,
        registered: Mutex::new(Some(registered)),
    };
    // Keep the incoming stream alive until Server::shutdown stops its accept
    // task. A finite stream can make ttrpc 0.10.1 panic on shutdown.
    let (incoming, sockets) = mpsc::channel(1);
    if incoming.send(Ok(runtime)).await.is_err() {
        return;
    }
    let mut server = Server::new()
        .add_listener(Listener::new(ReceiverStream::new(sockets)))
        .register_service(HashMap::from([(
            RUNTIME.to_owned(),
            Service {
                methods: HashMap::from([
                    (
                        "RegisterPlugin".to_owned(),
                        Box::new(register) as Box<dyn MethodHandler + Send + Sync>,
                    ),
                    (
                        "UpdateContainers".to_owned(),
                        Box::new(Updates) as Box<dyn MethodHandler + Send + Sync>,
                    ),
                ]),
                streams: HashMap::new(),
            },
        )]));
    if let Err(error) = server.start().await {
        tracing::warn!(%error, "NRI ttrpc server failed");
        return;
    }
    let client = Client::new(Socket::new(plugin));
    let graceful = tokio::select! {
        _ = stopping.wait_for(|stop| *stop) => true,
        _ = closed.wait_for(|close| *close) => false,
        ended = mux.join_next() => {
            if let Some(Ok(Err(error))) = ended {
                tracing::debug!(%error, "NRI mux closed");
            }
            false
        }
        result = connected(&nri, &client, registration, &pods, &containers) => {
            if let Err(error) = result {
                tracing::warn!(%error, "NRI session failed");
            }
            false
        }
    };
    drop(reservation);
    if graceful {
        let _ = protocol::call(&client, "Shutdown", &Empty {}, HOOK).await;
    }
    drop(client);
    mux.shutdown().await;
    if let Err(error) = server.shutdown().await {
        tracing::warn!(%error, "NRI ttrpc shutdown failed");
    }
    drop(incoming);
}

async fn connected(
    nri: &Nri,
    client: &Client,
    registration: oneshot::Receiver<String>,
    pods: &Pods,
    containers: &Containers,
) -> Result<(), SessionError> {
    let registration_deadline = Instant::now() + REGISTER;
    let index = timeout_at(registration_deadline, registration)
        .await
        .map_err(|_| SessionError::Expired)?
        .map_err(|_| SessionError::Unregistered)?;
    let response = timeout_at(
        registration_deadline,
        protocol::call(
            client,
            "Configure",
            &ConfigureRequest {
                runtime_name: crate::runtime::RUNTIME_NAME.to_owned(),
                runtime_version: env!("CARGO_PKG_VERSION").to_owned(),
                registration_timeout: i64::try_from(REGISTER.as_millis()).unwrap_or_default(),
                request_timeout: i64::try_from(HOOK.as_millis()).unwrap_or_default(),
                nri_version: VERSION.to_owned(),
                ..Default::default()
            },
            HOOK,
        ),
    )
    .await
    .map_err(|_| SessionError::Expired)??;
    let mask = ConfigureResponse::decode(response.as_slice())
        .map_err(|_| CallError::Invalid)?
        .events;
    if !Hook::check_mask(mask) {
        return Err(SessionError::EventMask);
    }

    let deadline = Instant::now() + SYNC;
    let _admission = timeout_at(deadline, nri.admission.write())
        .await
        .map_err(|_| SessionError::Expired)?;
    let (queue, mut deliveries) = mpsc::channel(QUEUE_ITEMS);
    let snapshot = {
        let mut peers = nri.peers();
        let peer = peers.get_mut(&index).ok_or(SessionError::Unregistered)?;
        peer.queue = Some(queue);
        peer.mask = mask;
        protocol::snapshot(pods, containers)
    };
    let response = protocol::call(
        client,
        "Synchronize",
        &snapshot,
        deadline.saturating_duration_since(Instant::now()),
    )
    .await?;
    if !response.is_empty() {
        return Err(CallError::Mutation.into());
    }
    // Drain changes made by termination/removal while Synchronize ran.
    // Checking for an empty queue and joining the active set share the
    // publication lock, so there is no gap or duplicated delivery.
    loop {
        let delivery = {
            let mut peers = nri.peers();
            let peer = peers.get_mut(&index).ok_or(SessionError::Unregistered)?;
            match deliveries.try_recv() {
                Ok(delivery) => delivery,
                Err(mpsc::error::TryRecvError::Empty) => {
                    peer.active = true;
                    tracing::info!(%index, name = %peer.name, required = peer.required, "NRI plugin synchronized");
                    break;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    return Err(SessionError::Unregistered);
                }
            }
        };
        timeout_at(deadline, deliver(client, delivery))
            .await
            .map_err(|_| SessionError::Expired)??;
    }
    drop(_admission);
    while let Some(delivery) = deliveries.recv().await {
        deliver(client, delivery).await?;
    }
    Ok(())
}

async fn deliver(client: &Client, mut delivery: Delivery) -> Result<(), CallError> {
    let result = timeout_at(delivery.deadline, async {
        if let Some(previous) = delivery.previous.take() {
            let _ = previous.await;
        }
        delivery
            .event
            .send(
                client,
                delivery
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .min(HOOK),
            )
            .await
    })
    .await
    .unwrap_or(Err(CallError::Timeout));
    // An explicit veto is an ordinary response. Malformed or stalled
    // connections are retired and must reconnect and synchronize.
    let keep = matches!(
        result,
        Ok(()) | Err(CallError::Rejected | CallError::Mutation | CallError::TooLarge)
    );
    if let Some(reply) = delivery.result.take() {
        let _ = reply.send(result);
    } else if let Err(error) = result {
        tracing::warn!(%error, "NRI replay callback failed");
        if !keep {
            return Err(error);
        }
    }
    if keep {
        Ok(())
    } else {
        Err(CallError::Disconnected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bound_socket_refuses_a_live_listener_and_retires_only_its_inode() {
        let id = crate::sandbox::new_id().unwrap();
        // macOS has a 104-byte sun_path and a long default TMPDIR.
        let scratch = Path::new("/tmp").join(format!("nok-nri-{}", &id[..16]));
        fs::DirBuilder::new().mode(0o700).create(&scratch).unwrap();
        let path = scratch.join("nri/socket");
        let uid = rustix::process::geteuid().as_raw();

        let bound = Bound::bind(&path, uid).await.unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(Bound::bind(&path, uid).await.is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "another file").unwrap();
        drop(bound);
        assert_eq!(fs::read_to_string(&path).unwrap(), "another file");
        assert!(Bound::bind(&path, uid).await.is_err());
        fs::remove_file(&path).unwrap();

        let stale = UnixListener::bind(&path).unwrap();
        drop(stale);
        let fresh = Bound::bind(&path, uid).await.unwrap();
        drop(fresh);
        assert!(!path.exists());
        fs::remove_dir_all(scratch).unwrap();
    }
}
