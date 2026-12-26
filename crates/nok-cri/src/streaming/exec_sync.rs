//! Ownership of a non-TTY ExecSync request outlives its gRPC future.

mod child;

use std::future::pending;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use nok_runtime::exec_sync::{self, Message, Packet};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use tokio::net::UnixDatagram;
use tokio::process::Child;
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{Instant, sleep_until};

use super::exec::{SyncError, SyncOutput, collect, sync_output};
use child::{CommandChild, ReapedCommand};

const REGISTER_LIMIT: Duration = Duration::from_secs(1);
const CLEANUP_LIMIT: Duration = Duration::from_secs(1);
const HELPER_CANCEL_LIMIT: Duration = Duration::from_millis(100);
// Each active request reserves capacity for its own late recovery. A request
// whose kernel exit is delayed cannot make background ownership unbounded.
static OWNERS: Semaphore = Semaphore::const_new(64);

type Result = std::result::Result<SyncOutput, SyncError>;
type Socket = UnixDatagram;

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

fn socket(fd: OwnedFd) -> io::Result<Socket> {
    // Register readiness through Tokio's owning socket type. Actual I/O uses
    // recvmsg/sendmsg to preserve SOCK_SEQPACKET framing and descriptor data.
    let socket = std::os::unix::net::UnixDatagram::from(fd);
    socket.set_nonblocking(true)?;
    UnixDatagram::from_std(socket)
}

async fn receive(socket: &Socket) -> io::Result<Option<Packet>> {
    socket
        .async_io(tokio::io::Interest::READABLE, || {
            exec_sync::receive(socket, true)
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

enum Registration {
    NotLaunched,
    AwaitingChild,
    Observed,
}

impl Registration {
    fn confirm_cleanup(&self, helper: ExitStatus) -> io::Result<()> {
        if let (Self::AwaitingChild, Some(signal)) = (self, helper.signal()) {
            return Err(io::Error::other(format!(
                "helper killed by signal {signal} before child registration was confirmed; ExecSync cleanup is unverified"
            )));
        }
        Ok(())
    }
}

struct Gate {
    helper: Socket,
    command: Option<Socket>,
    child: Option<CommandChild>,
    registration: Registration,
    finished: bool,
    released: bool,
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
            let socket = socket(packet_fd(packet, Message::Relay)?)?;
            self.command = Some(socket);
            if !stopping {
                exec_sync::send(&self.helper, Message::Launch, &[])?;
                self.registration = Registration::AwaitingChild;
            }
        }
        if let Some(socket) = &self.command {
            if stopping {
                exec_sync::cancel(socket);
            }
            let packet = receive(socket).await?;
            self.finished = true;
            if let Some(packet) = packet {
                self.child = CommandChild::register(packet_fd(packet, Message::Register)?, helper)?;
                self.registration = Registration::Observed;
            }
        }
        Ok(())
    }

    fn release(&mut self, helper: Pid) -> io::Result<bool> {
        let (Some(socket), Some(child)) = (&self.command, &self.child) else {
            return Ok(false);
        };
        if child.parent()? != Some(helper) {
            return Ok(false);
        }
        exec_sync::send(socket, Message::Release, &[])?;
        self.released = true;
        Ok(true)
    }

    fn cancel(&self) {
        exec_sync::cancel(&self.helper);
        if let Some(command) = &self.command {
            exec_sync::cancel(command);
        }
    }
}

struct Session {
    helper: Child,
    helper_id: Pid,
    helper_fd: OwnedFd,
    gate: Gate,
}

struct Completion {
    helper: ExitStatus,
    released: bool,
    reaped: Option<ReapedCommand>,
}

impl Completion {
    fn exit_code(self) -> std::result::Result<i32, SyncError> {
        if self.released
            && let Some(command) = &self.reaped
            && !command.forced
        {
            // An already ended command was consumed by nokd. Its observed
            // status takes precedence over the helper's own exit.
            return Ok(command.status.exit_code());
        }
        if let Some(signal) = self.helper.signal() {
            return Err(failed(format!(
                "helper killed by signal {signal}, command exit status unavailable"
            )));
        }
        match self.helper.code() {
            // Preserve command-not-found and setup errors from the helper,
            // including before any command could register.
            Some(code @ (126 | 127)) => Ok(code),
            // A normally exiting helper forwards its waited command's code.
            // For a signalled command this is a normal helper exit of 128+n.
            Some(code) if self.released && self.reaped.is_none() => Ok(code),
            _ => Err(failed(format!(
                "command exit status unavailable (helper {})",
                self.helper
            ))),
        }
    }
}

impl Session {
    fn stop_helper(&self) -> io::Result<()> {
        match pidfd_send_signal(&self.helper_fd, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    async fn cleanup(mut self, started: Instant) -> io::Result<Completion> {
        self.gate.cancel();
        let limit = started + HELPER_CANCEL_LIMIT;
        // Do not consume the helper wait while the registration endpoint can
        // still deliver a PID. Its PID also reserves the private session.
        let (gate, escalated) =
            match tokio::time::timeout_at(limit, self.gate.register(self.helper_id, true)).await {
                Ok(result) => (result, false),
                Err(_) => {
                    self.stop_helper()?;
                    (self.gate.register(self.helper_id, true).await, true)
                }
            };
        let status = if escalated {
            self.helper.wait().await
        } else {
            match tokio::time::timeout_at(limit, self.helper.wait()).await {
                Ok(result) => result,
                Err(_) => {
                    self.stop_helper()?;
                    self.helper.wait().await
                }
            }
        };
        let reaped = match self.gate.child {
            Some(child) => child.reclaim().await?,
            None => None,
        };
        if let Some(command) = &reaped {
            tracing::debug!(?command, "reaped adopted ExecSync command");
        }
        gate?;
        let helper = status?;
        self.gate.registration.confirm_cleanup(helper)?;
        Ok(Completion {
            helper,
            released: self.gate.released,
            reaped,
        })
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

    };
    if let Err(error) = registered {
        return End::Failed(failed(error));
    }
    if reply.is_closed() {
        return End::Cancel;
    }
    if execution.is_some_and(|at| Instant::now() >= at) {
        return timed_out();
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
        result = session.helper.wait() => match result {
            Ok(_) => End::Helper,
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
        match exec_sync::send(&session.gate.helper, Message::Begin, &[]) {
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
        End::Helper if reply.is_closed() => {
            drop_output(stdout, stderr);
            return;
        }
        End::Helper => match cleaned.map_err(failed).and_then(Completion::exit_code) {
            Ok(code) => Ok(sync_output(code, stdout, stderr).await),
            Err(error) => {
                drop_output(stdout, stderr);
                Err(error)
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
    let owner = socket(owner)?;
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
        Ok((id, pidfd_open(id, PidfdFlags::empty())?))
    };
    let (helper_id, helper_fd) = match setup() {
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
        registration: Registration::NotLaunched,
        finished: false,
        released: false,
    };
    Ok((
        Session {
            helper,
            helper_id,
            helper_fd,
            gate,
        },
        start,
    ))
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    use super::*;
    use child::ReapedStatus;

    #[test]
    fn a_signalled_helper_cannot_confirm_cleanup_after_unobserved_launch() {
        let signalled = ExitStatus::from_raw(9);
        let error = Registration::AwaitingChild
            .confirm_cleanup(signalled)
            .unwrap_err();
        assert!(error.to_string().contains("cleanup is unverified"));
        Registration::NotLaunched
            .confirm_cleanup(signalled)
            .unwrap();
        Registration::Observed.confirm_cleanup(signalled).unwrap();
        for code in [126, 127] {
            Registration::AwaitingChild
                .confirm_cleanup(ExitStatus::from_raw(code << 8))
                .unwrap();
        }
    }

    #[test]
    fn normal_helper_codes_are_distinct_from_helper_signals() {
        for code in [0, 7, 126, 127, 137] {
            let completion = Completion {
                helper: ExitStatus::from_raw(code << 8),
                released: true,
                reaped: None,
            };
            assert_eq!(completion.exit_code().unwrap(), code);
        }
        let signalled_helper = Completion {
            helper: ExitStatus::from_raw(9),
            released: true,
            reaped: None,
        };
        assert!(matches!(
            signalled_helper.exit_code(),
            Err(SyncError::Failed(_))
        ));
    }

    #[test]
    fn unregistered_commands_only_preserve_known_startup_codes() {
        for code in [126, 127] {
            let completion = Completion {
                helper: ExitStatus::from_raw(code << 8),
                released: false,
                reaped: None,
            };
            assert_eq!(completion.exit_code().unwrap(), code);
        }
        for raw in [0, 9, 137 << 8] {
            let completion = Completion {
                helper: ExitStatus::from_raw(raw),
                released: false,
                reaped: None,
            };
            assert!(matches!(completion.exit_code(), Err(SyncError::Failed(_))));
        }
    }

    #[test]
    fn uses_observed_command_status_after_helper_death_but_not_cleanup_kill() {
        for status in [ReapedStatus::Code(7), ReapedStatus::Signal(15)] {
            let expected = status.exit_code();
            let completion = Completion {
                helper: ExitStatus::from_raw(9),
                released: true,
                reaped: Some(ReapedCommand {
                    status,
                    forced: false,
                }),
            };
            assert_eq!(completion.exit_code().unwrap(), expected);
        }
        let killed_during_recovery = Completion {
            helper: ExitStatus::from_raw(9),
            released: true,
            reaped: Some(ReapedCommand {
                status: ReapedStatus::Signal(9),
                forced: true,
            }),
        };
        assert!(matches!(
            killed_during_recovery.exit_code(),
            Err(SyncError::Failed(_))
        ));
    }

    #[tokio::test]
    async fn sequenced_socket_reads_a_late_registration_after_cancel() {
        let (owner, command) = exec_sync::pair().unwrap();
        let owner = socket(owner).unwrap();
        exec_sync::cancel(&owner);
        assert!(exec_sync::receive(&command, false).unwrap().is_none());

        let (fd, _) = exec_sync::pair().unwrap();
        exec_sync::send(&command, Message::Register, &[fd.as_fd()]).unwrap();
        let received = tokio::time::timeout(Duration::from_secs(1), receive(&owner))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(received.message, Message::Register);
        assert!(received.fd.is_some());
    }
}
