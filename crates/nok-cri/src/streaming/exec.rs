//! Running the exec helper for `Exec` (over remotecommand) and `ExecSync`.
//! The command comes from the backend, ready to spawn; here it gets pipes
//! or a pty and is waited for. A client that goes away or a time limit
//! ends it with SIGKILL to the process group the helper leads.

use std::io;
use std::os::fd::OwnedFd;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Child;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
#[cfg(target_os = "linux")]
use tracing::Instrument;

use super::remotecommand::{Size, Streams, sizes};
use super::spdy::{Incoming, Sender};

/// How long output may keep coming after the command ended: what is left
/// in the pipes. A background process that holds them is not waited for.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);
/// Most bytes of each output `ExecSync` returns; the rest is read and
/// dropped. Both fit in kubelet's 16 MiB gRPC messages.
pub const MAX_SYNC_OUTPUT: usize = 4 * 1024 * 1024;
const BUF: usize = 32 * 1024;

async fn session_ended(new: &mut mpsc::Receiver<Incoming>) {
    // Streams opened after the ones asked for are dropped.
    while new.recv().await.is_some() {}
}

/// Drops the prepared command if the streaming session closes.
pub(super) async fn prepare(
    new: &mut mpsc::Receiver<Incoming>,
    command: impl Future<Output = Result<std::process::Command, tonic::Status>>,
) -> Option<Result<std::process::Command, tonic::Status>> {
    tokio::select! {
        biased;
        () = session_ended(new) => None,
        result = command => (!new.is_closed()).then_some(result),
    }
}

/// The exit code the client sees: a helper killed by a signal is
/// 128 + its number, as a shell says.
fn code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// Kills the helper and its command: SIGKILL to the process group the
/// helper leads (in a new group with pipes, its own session with a tty).
/// Only the helper if it leads none, so a stray group is never hit.
fn terminate(child: &Child) {
    use rustix::process::{Pid, Signal, getpgid, kill_process, kill_process_group};
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw);
    if let Some(pid) = pid {
        let pgid = getpgid(Some(pid));
        let result = if pgid == Ok(pid) {
            kill_process_group(pid, Signal::KILL)
        } else {
            kill_process(pid, Signal::KILL)
        };
        if timeout_fixture() {
            tracing::debug!(target: "cri_exec_timeout", %pid, ?pgid, ?result, "helper SIGKILL");
        }
    }
}

fn timeout_fixture() -> bool {
    tracing::Span::current()
        .metadata()
        .is_some_and(|info| info.target() == "cri_exec_timeout" && info.name() == "timeout_fixture")
}

/// Waits for the helper; if the session ends first, terminates it.
async fn wait_or_hang_up(child: &mut Child, new: &mut mpsc::Receiver<Incoming>) -> io::Result<i32> {
    tokio::select! {
        status = child.wait() => return status.map(code),
        () = session_ended(new) => terminate(child),
    }
    child.wait().await.map(code)
}

async fn pump_out(mut from: impl AsyncRead + Unpin, tx: Sender, id: u32) {
    let mut buf = vec![0u8; BUF];
    while let Ok(n) = from.read(&mut buf).await {
        if n == 0 || !tx.data(id, &buf[..n]).await {
            break;
        }
    }
}

async fn pump_in(mut data: mpsc::Receiver<Bytes>, mut to: impl AsyncWrite + Unpin) {
    while let Some(chunk) = data.recv().await {
        if to.write_all(&chunk).await.is_err() {
            break;
        }
    }
    // Dropping `to` closes the command's input.
    let _ = to.shutdown().await;
}

/// Lets the outputs drain for a while, then stops the rest.
async fn drain(outputs: Vec<JoinHandle<()>>, others: Vec<JoinHandle<()>>) {
    for task in &others {
        task.abort();
    }
    let deadline = tokio::time::Instant::now() + OUTPUT_GRACE;
    for mut task in outputs {
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            task.abort();
        }
    }
}

/// Runs `command` with the session's streams and returns its exit code.
pub async fn run(
    tx: &Sender,
    new: &mut mpsc::Receiver<Incoming>,
    streams: &mut Streams,
    command: std::process::Command,
    tty: bool,
) -> Result<i32, String> {
    if tty {
        run_tty(tx, new, streams, command).await
    } else {
        run_pipes(tx, new, streams, command).await
    }
}

fn piped(wanted: bool) -> Stdio {
    if wanted {
        Stdio::piped()
    } else {
        Stdio::null()
    }
}

fn spawn(
    command: &mut tokio::process::Command,
    new: &mpsc::Receiver<Incoming>,
) -> Result<Child, String> {
    if new.is_closed() {
        return Err("the connection closed".to_owned());
    }
    command
        .spawn()
        .map_err(|e| format!("start the exec helper: {e}"))
}

async fn run_pipes(
    tx: &Sender,
    new: &mut mpsc::Receiver<Incoming>,
    streams: &mut Streams,
    command: std::process::Command,
) -> Result<i32, String> {
    let mut command = tokio::process::Command::from(command);
    command
        .process_group(0)
        .stdin(piped(streams.stdin.is_some()))
        .stdout(piped(streams.stdout.is_some()))
        .stderr(piped(streams.stderr.is_some()));
    let mut child = spawn(&mut command, new)?;
    drop(command);
    let mut others = Vec::new();
    if let (Some(writer), Some(stream)) = (child.stdin.take(), streams.stdin.as_mut()) {
        others.push(tokio::spawn(pump_in(stream.take_data(), writer)));
    }
    let mut outputs = Vec::new();
    if let (Some(reader), Some(id)) = (child.stdout.take(), streams.stdout) {
        outputs.push(tokio::spawn(pump_out(reader, tx.clone(), id)));
    }
    if let (Some(reader), Some(id)) = (child.stderr.take(), streams.stderr) {
        outputs.push(tokio::spawn(pump_out(reader, tx.clone(), id)));
    }
    let code = wait_or_hang_up(&mut child, new)
        .await
        .map_err(|e| format!("wait for the exec helper: {e}"));
    drain(outputs, others).await;
    code
}

/// A pty: the master, read and written in tokio's blocking threads (a
/// registered `AsyncFd` would need unsafe code), and the slave for the
/// helper.
struct Pty {
    master: OwnedFd,
    slave: OwnedFd,
}

impl Pty {
    fn open() -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags};
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        // Close-on-exec at once: other helpers start meanwhile.
        #[cfg(target_os = "linux")]
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;
        let master = openpt(flags)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let name = ptsname(&master, Vec::new())?;
        let slave = rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self { master, slave })
    }
}

fn resize(fd: &OwnedFd, size: Size) {
    let size = rustix::termios::Winsize {
        ws_row: size.height,
        ws_col: size.width,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _ = rustix::termios::tcsetwinsize(fd, size);
}

async fn run_tty(
    tx: &Sender,
    new: &mut mpsc::Receiver<Incoming>,
    streams: &mut Streams,
    command: std::process::Command,
) -> Result<i32, String> {
    let Pty { master, slave } = Pty::open().map_err(|e| format!("pty: {e}"))?;
    let copy = |fd: &OwnedFd| fd.try_clone().map_err(|e| format!("pty: {e}"));
    let mut command = tokio::process::Command::from(command);
    command
        .stdin(copy(&slave)?)
        .stdout(copy(&slave)?)
        .stderr(slave);
    let spawned = spawn(&mut command, new);
    // Our copies of the slave must go, or the master never sees the end.
    drop(command);
    let mut child = spawned?;
    // One descriptor each, so a pending read does not hold up a write.
    let writer = copy(&master)?;
    let sizer = copy(&master)?;
    let reader = tokio::fs::File::from_std(std::fs::File::from(master));

    let mut others = Vec::new();
    if let Some(stream) = streams.resize.as_mut() {
        let mut data = stream.take_data();
        let master = sizer;
        others.push(tokio::spawn(async move {
            let mut buf = Vec::new();
            while let Some(chunk) = data.recv().await {
                buf.extend_from_slice(&chunk);
                for size in sizes(&mut buf) {
                    resize(&master, size);
                }
            }
        }));
    }
    if let Some(stream) = streams.stdin.as_mut() {
        let mut data = stream.take_data();
        let mut writer = tokio::fs::File::from_std(std::fs::File::from(writer));
        others.push(tokio::spawn(async move {
            while let Some(chunk) = data.recv().await {
                if writer.write_all(&chunk).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        }));
    }
    // Read even without a stdout stream, so the command never blocks.
    let output = {
        let (tx, id) = (tx.clone(), streams.stdout);
        let mut reader = reader;
        tokio::spawn(async move {
            let mut buf = vec![0u8; BUF];
            // EIO once every slave is closed.
            while let Ok(n @ 1..) = reader.read(&mut buf).await {
                if let Some(id) = id
                    && !tx.data(id, &buf[..n]).await
                {
                    break;
                }
            }
        })
    };
    let code = wait_or_hang_up(&mut child, new)
        .await
        .map_err(|e| format!("wait for the exec helper: {e}"));
    drain(vec![output], others).await;
    code
}

/// What `ExecSync` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub code: i32,
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("command timed out after {0:?}")]
    Timeout(Duration),
    #[error("{0}")]
    Failed(String),
}

/// Up to [`MAX_SYNC_OUTPUT`] bytes of `from`; the rest is read and dropped.
async fn collect(mut from: impl AsyncRead + Unpin) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = vec![0u8; BUF];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        let room = MAX_SYNC_OUTPUT - kept.len();
        kept.extend_from_slice(&buf[..n.min(room)]);
    }
    kept
}

/// Runs `command` without input and collects its output; past `timeout`
/// (`None`: none) it is terminated.
pub async fn run_sync(
    command: std::process::Command,
    timeout: Option<Duration>,
) -> Result<SyncOutput, SyncError> {
    let mut command = tokio::process::Command::from(command);
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| SyncError::Failed(format!("start the exec helper: {e}")))?;
    drop(command);
    let stdout = child.stdout.take().map(|r| tokio::spawn(collect(r)));
    let stderr = child.stderr.take().map(|r| tokio::spawn(collect(r)));
    let waited = match timeout {
        Some(limit) => match tokio::time::timeout(limit, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                #[cfg(target_os = "linux")]
                let probe = child.id().filter(|_| timeout_fixture()).map(|pid| {
                    let probe = crate::exec_timeout_diagnostics::ExecTimeout::capture(pid);
                    probe.snapshot("before helper SIGKILL");
                    probe
                });
                terminate(&child);
                let waited = child.wait().await;
                if timeout_fixture() {
                    tracing::debug!(target: "cri_exec_timeout", ?waited, "helper wait returned");
                }
                #[cfg(target_os = "linux")]
                if let Some(probe) = probe {
                    probe.snapshot("after helper wait");
                    tokio::spawn(
                        async move {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            probe.snapshot("after helper wait + 100 ms");
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            probe.snapshot("after helper wait + 10.1 s");
                        }
                        .in_current_span(),
                    );
                }
                return Err(SyncError::Timeout(limit));
            }
        },
        None => child.wait().await,
    };
    let status = waited.map_err(|e| SyncError::Failed(format!("wait: {e}")))?;
    let output = |task: Option<JoinHandle<Vec<u8>>>| async move {
        let mut task = task?;
        match tokio::time::timeout(OUTPUT_GRACE, &mut task).await {
            Ok(collected) => collected.ok(),
            Err(_) => {
                task.abort();
                None
            }
        }
    };
    Ok(SyncOutput {
        stdout: output(stdout).await.unwrap_or_default(),
        stderr: output(stderr).await.unwrap_or_default(),
        code: code(status),
    })
}

#[cfg(test)]
#[path = "exec_tests.rs"]
mod tests;
