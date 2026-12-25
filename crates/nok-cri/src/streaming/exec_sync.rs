//! Ownership of a non-TTY ExecSync request outlives its gRPC future.

mod child;

use std::future::pending;
use std::io;
use std::os::fd::OwnedFd;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use nok_runtime::exec_sync::{self, Message, Packet};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use tokio::io::unix::AsyncFd;
use tokio::process::Child;
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{Instant, sleep_until};

use super::exec::{SyncError, SyncOutput, collect, sync_output};
use child::CommandChild;

const REGISTER_LIMIT: Duration = Duration::from_secs(1);
const CLEANUP_LIMIT: Duration = Duration::from_secs(1);
const HELPER_CANCEL_LIMIT: Duration = Duration::from_millis(100);
// Each active request reserves capacity for its own late recovery. A request
// whose kernel exit is delayed cannot make background ownership unbounded.
static OWNERS: Semaphore = Semaphore::const_new(64);

type Result = std::result::Result<SyncOutput, SyncError>;
type Socket = AsyncFd<OwnedFd>;

pub(crate) async fn run(command: Command, timeout: Option<Duration>) -> Result {
    let permit = OWNERS.try_acquire().map_err(|_| SyncError::Busy)?;
    let (reply, result) = oneshot::channel();
    tokio::spawn(async move {
        let _permit = permit;
        supervise(command, timeout, reply).await;
    });
    result.await.unwrap_or_else(|error| Err(failed(error)))
}

fn failed(error: impl std::fmt::Display) -> SyncError {
    SyncError::Failed(format!("supervise ExecSync: {error}"))
}

async fn receive(socket: &Socket) -> io::Result<Option<Packet>> {
    socket
        .async_io(tokio::io::Interest::READABLE, |fd| {
            exec_sync::receive(fd, true)
        })
        .await
}

fn packet_fd(packet: Packet, wanted: Message) -> io::Result<OwnedFd> {
    match packet {
        Packet {
            message,
            fd: Some(fd),
        } if message == wanted => Ok(fd),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

struct Gate {
    helper: Socket,
    command: Option<Socket>,
    child: Option<CommandChild>,
    finished: bool,
}

impl Gate {
    async fn register(&mut self, helper: Pid, stopping: bool) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        if self.command.is_none() {
            let Some(packet) = receive(&self.helper).await? else {
                self.finished = true;
                return Ok(());
            };
            let socket = Socket::new(packet_fd(packet, Message::Relay)?)?;
            self.command = Some(socket);
            if !stopping {
                exec_sync::send(self.helper.get_ref(), Message::Launch, &[])?;
            }
        }
        if let Some(socket) = &self.command {
            if stopping {
                exec_sync::cancel(socket.get_ref());
            }
            let packet = receive(socket).await?;
            self.finished = true;
            if let Some(packet) = packet {
                self.child = CommandChild::register(packet_fd(packet, Message::Register)?, helper)?;
            }
        }
        Ok(())
    }

    fn release(&self, helper: Pid) -> io::Result<bool> {
        let (Some(socket), Some(child)) = (&self.command, &self.child) else {
            return Ok(false);
        };
        if child.parent()? != Some(helper) {
            return Ok(false);
        }
        exec_sync::send(socket.get_ref(), Message::Release, &[])?;
        Ok(true)
    }

    fn cancel(&self) {
        exec_sync::cancel(self.helper.get_ref());
        if let Some(command) = &self.command {
            exec_sync::cancel(command.get_ref());
        }
    }
}

struct Session {
    helper: Child,
    helper_id: Pid,
    helper_exit: Socket,
    gate: Gate,
}

async fn readable(fd: &Socket) -> io::Result<()> {
    let _ready = fd.readable().await?;
    Ok(())
}

impl Session {
    async fn cleanup(mut self, started: Instant) -> io::Result<ExitStatus> {
        self.gate.cancel();
        let helper = async {
            if tokio::time::timeout_at(started + HELPER_CANCEL_LIMIT, readable(&self.helper_exit))
                .await
                .is_err()
            {
                match pidfd_send_signal(self.helper_exit.get_ref(), Signal::KILL) {
                    Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                    Err(err) => return Err(err.into()),
                }
            }
            readable(&self.helper_exit).await
        };
        // Keep the helper wait unconsumed while the registration endpoint can
        // still deliver a PID. Its PID is also the private session's number.
        let (gate, ended) = tokio::join!(self.gate.register(self.helper_id, true), helper);
        let status = self.helper.wait().await;
        if let Some(child) = self.gate.child {
            child.reclaim().await?;
        }
        gate?;
        ended?;
        status
    }
}

enum End {
    Helper,
    Cancel,
    Failed(SyncError),
}

async fn deadline(at: Option<Instant>) {
    if let Some(at) = at {
        sleep_until(at).await;
    } else {
        pending().await
    }
}

async fn operation(
    session: &mut Session,
    reply: &mut oneshot::Sender<Result>,
    start: Instant,
    timeout: Option<Duration>,
) -> End {
    let timed_out = || End::Failed(SyncError::Timeout(timeout.unwrap_or_default()));
    let execution = timeout.and_then(|limit| start.checked_add(limit));
    let registered = tokio::select! {
        biased;
        () = reply.closed() => return End::Cancel,
        () = deadline(execution) => return timed_out(),
        () = sleep_until(start + REGISTER_LIMIT) => {
            return End::Failed(failed("command registration timed out"));
        }
        result = session.gate.register(session.helper_id, false) => result,
        result = readable(&session.helper_exit) => {
            return match result {
                Ok(()) => End::Helper,
                Err(error) => End::Failed(failed(error)),
            };
        }
    };
    if let Err(error) = registered {
        return End::Failed(failed(error));
    }
    match session.gate.release(session.helper_id) {
        Ok(true) => {}
        Ok(false) => return End::Helper,
        Err(error) => return End::Failed(failed(error)),
    }
    tokio::select! {
        biased;
        () = reply.closed() => End::Cancel,
        () = deadline(execution) => timed_out(),
        result = readable(&session.helper_exit) => match result {
            Ok(()) => End::Helper,
            Err(error) => End::Failed(failed(error)),
        }
    }
}

async fn supervise(
    command: Command,
    timeout: Option<Duration>,
    mut reply: oneshot::Sender<Result>,
) {
    if reply.is_closed() {
        return;
    }
    let (mut session, start) = match start_helper(command).await {
        Ok(value) => value,
        Err(error) => {
            let _ = reply.send(Err(failed(error)));
            return;
        }
    };
    let mut stdout = session
        .helper
        .stdout
        .take()
        .map(|r| tokio::spawn(collect(r)));
    let mut stderr = session
        .helper
        .stderr
        .take()
        .map(|r| tokio::spawn(collect(r)));
    let end = if reply.is_closed() {
        End::Cancel
    } else {
        match exec_sync::send(session.gate.helper.get_ref(), Message::Begin, &[]) {
            Ok(()) => operation(&mut session, &mut reply, start, timeout).await,
            Err(error) => End::Failed(failed(error)),
        }
    };

    let started = Instant::now();
    let mut cleanup = std::pin::pin!(session.cleanup(started));
    let cleaned = tokio::select! {
        biased;
        result = &mut cleanup => result,
        () = sleep_until(started + CLEANUP_LIMIT) => {
            // Detach the RPC response from kernel exit latency, while the
            // bounded owner retains its exact handles for eventual recovery.
            drop_output(stdout.take(), stderr.take());
            let result = match end {
                End::Failed(error) => Err(error),
                _ => Err(failed("child cleanup timed out")),
            };
            let _ = reply.send(result);
            if let Err(error) = cleanup.await {
                tracing::warn!(%error, "late ExecSync cleanup failed");
            }
            return;
        }
    };

    let result = match end {
        End::Helper => match cleaned {
            Ok(status) if !reply.is_closed() => Ok(sync_output(status, stdout, stderr).await),
            Ok(_) => {
                drop_output(stdout, stderr);
                return;
            }
            Err(error) => {
                drop_output(stdout, stderr);
                Err(failed(error))
            }
        },
        End::Cancel | End::Failed(_) => {
            drop_output(stdout, stderr);
            if let Err(error) = cleaned {
                tracing::warn!(%error, "ExecSync cleanup failed");
            }
            match end {
                End::Failed(error) => Err(error),
                _ => return,
            }
        }
    };
    let _ = reply.send(result);
}

fn drop_output(
    stdout: Option<tokio::task::JoinHandle<Vec<u8>>>,
    stderr: Option<tokio::task::JoinHandle<Vec<u8>>>,
) {
    for task in [stdout, stderr].into_iter().flatten() {
        task.abort();
    }
}

async fn start_helper(command: Command) -> io::Result<(Session, Instant)> {
    let (owner, helper_socket) = exec_sync::pair()?;
    let owner = Socket::new(owner)?;
    let mut command = tokio::process::Command::from(command);
    command
        .stdin(Stdio::from(helper_socket))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut helper = command.spawn()?;
    let start = Instant::now();
    drop(command);
    let setup = || {
        let id = helper
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or(io::ErrorKind::InvalidData)?;
        let fd = Socket::new(pidfd_open(id, PidfdFlags::empty())?)?;
        Ok((id, fd))
    };
    let (helper_id, helper_exit) = match setup() {
        Ok(value) => value,
        Err(error) => {
            // No Begin was sent, so only this direct helper can exist.
            drop(owner);
            let _ = helper.kill().await;
            return Err(error);
        }
    };
    let gate = Gate {
        helper: owner,
        command: None,
        child: None,
        finished: false,
    };
    Ok((
        Session {
            helper,
            helper_id,
            helper_exit,
            gate,
        },
        start,
    ))
}
