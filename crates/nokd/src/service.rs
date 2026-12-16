//! Management API requests.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nok_api::v1::management_service_server::ManagementService;
use nok_api::v1::{
    BootStage, ContainerLogsRequest, ContainerLogsResponse, GetBootTimelineRequest,
    GetBootTimelineResponse, GetVersionRequest, GetVersionResponse, ListContainersRequest,
    ListContainersResponse, LogSource, PowerOffRequest, PowerOffResponse, PullImageRequest,
    PullImageResponse, RebootRequest, RebootResponse, RemoveContainerRequest,
    RemoveContainerResponse, RunContainerRequest, RunContainerResponse, StopContainerRequest,
    StopContainerResponse, StreamLogsRequest, StreamLogsResponse,
};
use nok_common::boot::stage;
use nok_runtime::log;
use nok_telemetry::{AUDIT, LogBuffer};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::server::{TcpConnectInfo, TlsConnectInfo};
use tonic::{Request, Response, Status};

use crate::audit::Audit;
use crate::auth::{Caller, Role};
use crate::boot::Recorder;
use crate::containers::{Containers, request as check};
use crate::kmsg;
use crate::power::{Action, Power};

const DEFAULT_TAIL: usize = 100;
const MAX_TAIL: usize = 10_000;
const MAX_STREAMS: usize = 16;
const MAX_STREAMS_PER_USER: usize = 4;
const MAX_STREAM_TIME: Duration = Duration::from_secs(60 * 60);
/// How often a following stream looks for new lines.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(500);
/// Lines waiting for a slow client.
const STREAM_QUEUE: usize = 64;

#[derive(Debug)]
pub struct Management<P> {
    pub power: P,
    pub logs: LogBuffer,
    pub kmsg: PathBuf,
    /// Becomes true when nokd stops; ends log streams.
    pub stopping: watch::Receiver<bool>,
    pub streams: StreamSlots,
    pub boot: Arc<Recorder>,
    /// Debug containers (WBS 2.13).
    pub containers: Arc<dyn Containers>,
}

impl<P: Power> Management<P> {
    /// Every change is recorded, including refused and failed ones.
    fn change(
        &self,
        caller: Result<(Caller, String), Status>,
        action: Action,
    ) -> Result<(), Status> {
        let (caller, remote) = caller.inspect_err(|e| {
            tracing::warn!(target: AUDIT, ?action, outcome = "refused", reason = e.message(), "change");
        })?;
        let record = |outcome: &str, reason: &str| {
            tracing::info!(
                target: AUDIT, user = caller.name, role = ?caller.role, remote,
                ?action, outcome, reason, "change"
            );
        };
        caller
            .require(Role::Operator)
            .inspect_err(|e| record("refused", e.message()))?;
        // Recorded first: the machine may stop before the result is known.
        record("requested", "");
        self.power.request(action).map_err(|e| {
            record("failed", &e.to_string());
            Status::internal("the request could not be passed to nok-init")
        })
    }
}

/// The caller, and the address it connects from.
fn caller<T>(request: &Request<T>) -> Result<(Caller, String), Status> {
    let info = request
        .extensions()
        .get::<TlsConnectInfo<TcpConnectInfo>>()
        .ok_or_else(|| Status::unauthenticated("not a TLS connection"))?;
    let remote = info.get_ref().remote_addr();
    let certs = info.peer_certs().unwrap_or_default();
    let cert = certs
        .first()
        .ok_or_else(|| Status::unauthenticated("no client certificate"))?;
    let remote = remote.map_or_else(|| "unknown".to_owned(), |a| a.to_string());
    Ok((Caller::from_certificate(cert)?, remote))
}

#[tonic::async_trait]
impl<P: Power> ManagementService for Management<P> {
    async fn get_version(
        &self,
        request: Request<GetVersionRequest>,
    ) -> Result<Response<GetVersionResponse>, Status> {
        caller(&request)?.0.require(Role::Reader)?;
        Ok(Response::new(GetVersionResponse {
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }))
    }

    type StreamLogsStream = ReceiverStream<Result<StreamLogsResponse, Status>>;

    async fn stream_logs(
        &self,
        request: Request<StreamLogsRequest>,
    ) -> Result<Response<Self::StreamLogsStream>, Status> {
        let (caller, _) = caller(&request)?;
        caller.require(Role::Reader)?;
        let request = request.into_inner();
        let tail = tail_lines(request.tail_lines)?;
        let source = LogSource::try_from(request.source).unwrap_or_default();
        let mut lines = self.open(source)?;
        let slot = self.streams.take(&caller.name)?;

        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        let mut stopping = self.stopping.clone();
        let follow = request.follow;
        tokio::spawn(async move {
            let _slot = slot;
            let send = send_lines(&mut lines, tail, follow, &tx);
            tokio::select! {
                () = send => {}
                () = tx.closed() => {}
                // Also ends when the sender is gone.
                _ = stopping.wait_for(|stop| *stop) => {}
                () = tokio::time::sleep(MAX_STREAM_TIME) => {}
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn reboot(
        &self,
        request: Request<RebootRequest>,
    ) -> Result<Response<RebootResponse>, Status> {
        self.change(caller(&request), Action::Reboot)?;
        Ok(Response::new(RebootResponse {}))
    }

    async fn power_off(
        &self,
        request: Request<PowerOffRequest>,
    ) -> Result<Response<PowerOffResponse>, Status> {
        self.change(caller(&request), Action::PowerOff)?;
        Ok(Response::new(PowerOffResponse {}))
    }

    async fn get_boot_timeline(
        &self,
        request: Request<GetBootTimelineRequest>,
    ) -> Result<Response<GetBootTimelineResponse>, Status> {
        caller(&request)?.0.require(Role::Reader)?;
        let timeline = self.boot.timeline();
        Ok(Response::new(GetBootTimelineResponse {
            boot_id: self.boot.boot_id().to_owned(),
            clock_synchronized: timeline.get(stage::TIME_SYNC).is_some(),
            stages: timeline
                .stages()
                .iter()
                .map(|stage| BootStage {
                    name: stage.name.clone(),
                    since_boot_ns: stage.since_boot_ns,
                    detail: stage.detail.clone(),
                })
                .collect(),
            boot_unix_ns: self.boot.boot_unix_ns(),
        }))
    }

    type PullImageStream = ReceiverStream<Result<PullImageResponse, Status>>;

    /// Answers once, when the image is ready: the request timeout covers
    /// only the start of a stream. The pull goes on if the client leaves.
    async fn pull_image(
        &self,
        request: Request<PullImageRequest>,
    ) -> Result<Response<Self::PullImageStream>, Status> {
        let image = &request.get_ref().image;
        let audit = Audit::begin(caller(&request), Role::Admin, "pull", image)?;
        let image = audit.check(check::image(image))?;
        audit.record("requested", "");
        let (tx, rx) = mpsc::channel(1);
        let containers = Arc::clone(&self.containers);
        tokio::spawn(async move {
            let pulled = audit.finish(containers.pull(image).await);
            let answer = pulled.map(|p| PullImageResponse {
                image: p.image,
                digest: p.digest,
            });
            let _ = tx.send(answer).await;
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn run_container(
        &self,
        request: Request<RunContainerRequest>,
    ) -> Result<Response<RunContainerResponse>, Status> {
        let audit = Audit::begin(caller(&request), Role::Admin, "run", &request.get_ref().id)?;
        let spec = audit.check(check::run(request.into_inner()))?;
        audit.record("requested", &spec.image.to_string());
        let pid = audit.finish(self.containers.run(spec).await)?;
        Ok(Response::new(RunContainerResponse { pid }))
    }

    async fn list_containers(
        &self,
        request: Request<ListContainersRequest>,
    ) -> Result<Response<ListContainersResponse>, Status> {
        caller(&request)?.0.require(Role::Reader)?;
        let containers = self.containers.list().await;
        Ok(Response::new(ListContainersResponse {
            containers: containers.into_iter().map(Into::into).collect(),
        }))
    }

    async fn stop_container(
        &self,
        request: Request<StopContainerRequest>,
    ) -> Result<Response<StopContainerResponse>, Status> {
        let request = request_parts(request);
        let audit = Audit::begin(request.0, Role::Admin, "stop", &request.1.id)?;
        let id = audit.check(check::id(&request.1.id))?;
        let timeout = audit.check(check::stop_timeout(request.1.timeout_seconds))?;
        audit.finish(self.containers.stop(&id, timeout).await)?;
        Ok(Response::new(StopContainerResponse {}))
    }

    async fn remove_container(
        &self,
        request: Request<RemoveContainerRequest>,
    ) -> Result<Response<RemoveContainerResponse>, Status> {
        let request = request_parts(request);
        let audit = Audit::begin(request.0, Role::Admin, "remove", &request.1.id)?;
        let id = audit.check(check::id(&request.1.id))?;
        audit.finish(self.containers.remove(&id).await)?;
        Ok(Response::new(RemoveContainerResponse {}))
    }

    type ContainerLogsStream = ReceiverStream<Result<ContainerLogsResponse, Status>>;

    /// The container's CRI log (WBS 2.12) through `nok_runtime::log::Follow`:
    /// the last lines, then, with `follow`, new ones until the container has
    /// ended and its last output is read.
    async fn container_logs(
        &self,
        request: Request<ContainerLogsRequest>,
    ) -> Result<Response<Self::ContainerLogsStream>, Status> {
        let (caller, _) = caller(&request)?;
        caller.require(Role::Reader)?;
        let request = request.into_inner();
        let id = check::id(&request.id)?;
        let tail = tail_lines(request.tail_lines)?;
        let (path, running) = self.containers.log(&id).await?;
        let slot = self.streams.take(&caller.name)?;

        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        let mut stopping = self.stopping.clone();
        let containers = Arc::clone(&self.containers);
        let follow = request.follow && running;
        tokio::spawn(async move {
            let _slot = slot;
            let send = send_container_lines(path, tail, follow, &id, containers, &tx);
            tokio::select! {
                () = send => {}
                () = tx.closed() => {}
                _ = stopping.wait_for(|stop| *stop) => {}
                () = tokio::time::sleep(MAX_STREAM_TIME) => {}
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

/// The caller and the message.
fn request_parts<T>(request: Request<T>) -> (Result<(Caller, String), Status>, T) {
    (caller(&request), request.into_inner())
}

fn tail_lines(requested: u32) -> Result<usize, Status> {
    match usize::try_from(requested) {
        Ok(0) => Ok(DEFAULT_TAIL),
        Ok(n) if n <= MAX_TAIL => Ok(n),
        _ => Err(Status::invalid_argument(format!(
            "tail_lines must be at most {MAX_TAIL}"
        ))),
    }
}

/// Where a stream takes its lines from.
#[derive(Debug)]
enum Lines {
    Kmsg(kmsg::Reader),
    Buffer {
        buffer: LogBuffer,
        position: Option<u64>,
    },
}

impl Lines {
    /// The first call returns at most `limit` past lines, later calls only new
    /// ones.
    fn next(&mut self, limit: usize) -> std::io::Result<Vec<String>> {
        match self {
            Lines::Kmsg(reader) => reader.read_new(limit),
            Lines::Buffer { buffer, position } => {
                let (lines, next) = match *position {
                    None => buffer.tail(limit),
                    Some(position) => buffer.since(position),
                };
                *position = Some(next);
                Ok(lines)
            }
        }
    }
}

impl<P> Management<P> {
    fn open(&self, source: LogSource) -> Result<Lines, Status> {
        let source = match source {
            LogSource::Kernel => kmsg::Source::Kernel,
            LogSource::NokInit => kmsg::Source::NokInit,
            LogSource::Nokd => {
                return Ok(Lines::Buffer {
                    buffer: self.logs.clone(),
                    position: None,
                });
            }
            LogSource::Unspecified => {
                return Err(Status::invalid_argument("unknown log source"));
            }
        };
        let reader = kmsg::Reader::open(&self.kmsg, source).map_err(|e| {
            tracing::warn!("cannot open the kernel log: {e}");
            Status::unavailable("the kernel log cannot be opened")
        })?;
        Ok(Lines::Kmsg(reader))
    }
}

async fn send_lines(
    lines: &mut Lines,
    tail: usize,
    follow: bool,
    tx: &mpsc::Sender<Result<StreamLogsResponse, Status>>,
) {
    let mut limit = tail;
    loop {
        match lines.next(limit) {
            Ok(new) => {
                for line in new {
                    if tx.send(Ok(StreamLogsResponse { line })).await.is_err() {
                        return;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("cannot read the log: {e}");
                let _ = tx
                    .send(Err(Status::internal("the log cannot be read")))
                    .await;
                return;
            }
        }
        if !follow {
            return;
        }
        limit = MAX_TAIL;
        tokio::time::sleep(FOLLOW_INTERVAL).await;
    }
}

type LogSender = mpsc::Sender<Result<ContainerLogsResponse, Status>>;

/// Sends lines; false once the client is gone.
async fn send_log(lines: Vec<log::Line>, tx: &LogSender) -> bool {
    for line in lines {
        let line = String::from_utf8_lossy(&line.content).into_owned();
        if tx.send(Ok(ContainerLogsResponse { line })).await.is_err() {
            return false;
        }
    }
    true
}

/// Reads the log in a blocking thread; `None` after an error was sent.
async fn poll_log(follow: log::Follow, tx: &LogSender) -> Option<(log::Follow, Vec<log::Line>)> {
    let mut follow = follow;
    let read = tokio::task::spawn_blocking(move || {
        let lines = follow.poll();
        (follow, lines)
    })
    .await;
    match read {
        Ok((follow, Ok(lines))) => Some((follow, lines)),
        Ok((_, Err(e))) => {
            tracing::warn!("cannot read a container log: {e}");
            let _ = tx
                .send(Err(Status::internal("the log cannot be read")))
                .await;
            None
        }
        Err(_) => None,
    }
}

async fn send_container_lines(
    path: PathBuf,
    tail: usize,
    follow: bool,
    id: &str,
    containers: Arc<dyn Containers>,
    tx: &LogSender,
) {
    let opened = tokio::task::spawn_blocking(move || log::Follow::new(path, Some(tail))).await;
    let (past, mut reader) = match opened {
        Ok(Ok(opened)) => opened,
        Ok(Err(e)) => {
            tracing::warn!("cannot read the log of {id}: {e}");
            let _ = tx
                .send(Err(Status::internal("the log cannot be read")))
                .await;
            return;
        }
        Err(_) => return,
    };
    if !send_log(past, tx).await {
        return;
    }
    let mut running = follow;
    while running {
        tokio::time::sleep(FOLLOW_INTERVAL).await;
        // Asked before reading: output written before the end is read
        // in this round or the last one.
        running = matches!(containers.log(id).await, Ok((_, true)));
        if !running {
            // The copy may still be writing what the container wrote last.
            tokio::time::sleep(FOLLOW_INTERVAL).await;
        }
        let Some((next, lines)) = poll_log(reader, tx).await else {
            return;
        };
        reader = next;
        if !send_log(lines, tx).await {
            return;
        }
    }
    // A last line without its end, such as output not ended by `\n`.
    send_log(reader.unfinished(), tx).await;
}

/// Limits open log streams, in total and for each user.
#[derive(Debug, Clone, Default)]
pub struct StreamSlots {
    users: Arc<Mutex<HashMap<String, usize>>>,
}

impl StreamSlots {
    fn take(&self, user: &str) -> Result<Slot, Status> {
        let mut users = self.lock();
        let own = users.get(user).copied().unwrap_or(0);
        if own >= MAX_STREAMS_PER_USER || users.values().sum::<usize>() >= MAX_STREAMS {
            return Err(Status::resource_exhausted("too many open log streams"));
        }
        users.insert(user.to_owned(), own + 1);
        Ok(Slot {
            slots: self.clone(),
            user: user.to_owned(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.users.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One open stream; given back when dropped.
#[derive(Debug)]
struct Slot {
    slots: StreamSlots,
    user: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut users = self.slots.lock();
        if let Some(count) = users.get_mut(&self.user) {
            *count -= 1;
            if *count == 0 {
                users.remove(&self.user);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_lines_has_a_default_and_a_maximum() {
        assert_eq!(tail_lines(0).unwrap(), DEFAULT_TAIL);
        assert_eq!(tail_lines(10_000).unwrap(), MAX_TAIL);
        assert!(tail_lines(10_001).is_err());
        assert!(tail_lines(u32::MAX).is_err());
    }

    #[test]
    fn streams_are_limited_per_user_and_in_total() {
        let slots = StreamSlots::default();
        let mut held: Vec<_> = (0..4).map(|_| slots.take("a").unwrap()).collect();
        assert!(slots.take("a").is_err());
        held.pop();
        held.push(slots.take("a").unwrap());
        for user in ["b", "c", "d"] {
            held.extend((0..4).map(|_| slots.take(user).unwrap()));
        }
        assert!(slots.take("e").is_err());
        drop(held);
        assert!(slots.lock().is_empty());
    }
}
