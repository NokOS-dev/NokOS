//! Attach over remotecommand. The container's output comes from its CRI
//! log, followed from the moment of attaching, so the output path is the
//! same with or without a client and after a nokd restart. Input goes to
//! the standard input pipe nokd keeps for a container made with `stdin`.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nok_runtime::log::{Follow, Line, Stream};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use super::remotecommand::Streams;
use super::spdy::{Incoming, Sender};

/// How often the log is read for new lines.
const POLL: Duration = Duration::from_millis(100);
/// How often the container is checked.
const CHECK: Duration = Duration::from_millis(500);
/// How long the log copy may take with a container's last output.
const LAST_OUTPUT: Duration = Duration::from_millis(300);

/// What attach connects to.
pub struct Target {
    /// The container's CRI log, if kubelet gave it one.
    pub log: Option<PathBuf>,
    /// A writer of its standard input, if it has one open.
    pub stdin: Option<OwnedFd>,
    /// Whether the container still runs.
    pub alive: Box<dyn Fn() -> bool + Send + Sync>,
    /// Called once the client's input ends, for `stdin_once`.
    pub input_ended: Box<dyn FnOnce() + Send>,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("log", &self.log)
            .field("stdin", &self.stdin.is_some())
            .finish_non_exhaustive()
    }
}

/// Follows `log` in a blocking task until `stop`, then reads it once more
/// and sends the unfinished lines too.
fn follow(
    log: PathBuf,
    stop: Arc<AtomicBool>,
    lines: mpsc::Sender<Line>,
    started: oneshot::Sender<()>,
) -> Result<(), String> {
    let followed = Follow::new(&log, Some(0)).map_err(|e| format!("read the log: {e}"));
    // Input may flow now: what it causes is past the starting point.
    let _ = started.send(());
    let (_, mut follow) = followed?;
    loop {
        let stopping = stop.load(Ordering::Acquire);
        let mut new = follow.poll().map_err(|e| format!("read the log: {e}"))?;
        if stopping {
            new.extend(follow.unfinished());
        }
        for line in new {
            if lines.blocking_send(line).is_err() {
                return Ok(());
            }
        }
        if stopping {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

/// Serves attach until the container ends or the client goes away.
pub async fn run(
    tx: &Sender,
    new: &mut mpsc::Receiver<Incoming>,
    streams: &mut Streams,
    target: Target,
) -> Result<i32, String> {
    let Target {
        log,
        stdin,
        alive,
        input_ended,
    } = target;
    let stop = Arc::new(AtomicBool::new(false));
    let (started_tx, started) = oneshot::channel();
    let output = log.map(|log| {
        let (lines_tx, mut lines) = mpsc::channel::<Line>(64);
        let stopping = Arc::clone(&stop);
        let reader =
            tokio::task::spawn_blocking(move || follow(log, stopping, lines_tx, started_tx));
        let (tx, stdout, stderr) = (tx.clone(), streams.stdout, streams.stderr);
        let writer = tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                // Without a stderr stream (a tty), both go to stdout.
                let id = match line.stream {
                    Stream::Stdout => stdout,
                    Stream::Stderr => stderr.or(stdout),
                };
                let Some(id) = id else { continue };
                let mut data = line.content;
                if !line.partial {
                    data.push(b'\n');
                }
                if !tx.data(id, &data).await {
                    break;
                }
            }
        });
        (reader, writer)
    });

    // Without a log there is nothing to wait for (the sender is dropped).
    let _ = started.await;
    let input = match (streams.stdin.as_mut(), stdin) {
        (Some(stream), Some(fd)) => {
            let mut data = stream.take_data();
            let mut pipe = tokio::net::unix::pipe::Sender::from_owned_fd(fd)
                .map_err(|e| format!("the container's input: {e}"))?;
            Some(tokio::spawn(async move {
                while let Some(chunk) = data.recv().await {
                    if pipe.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
                drop(pipe);
                input_ended();
            }))
        }
        _ => None,
    };

    let mut check = tokio::time::interval(CHECK);
    loop {
        tokio::select! {
            _ = check.tick() => if !alive() {
                // Its last output may still be on the way into the log.
                tokio::time::sleep(LAST_OUTPUT).await;
                break;
            },
            stream = new.recv() => if stream.is_none() { break },
        }
    }
    // A client that went away ends its input too, which `stdin_once` must
    // see; a container that ended needs none.
    if let Some(mut task) = input
        && tokio::time::timeout(Duration::from_secs(1), &mut task)
            .await
            .is_err()
    {
        task.abort();
    }
    stop.store(true, Ordering::Release);
    if let Some((reader, writer)) = output {
        // The last poll is quick; a stuck read is not waited for long.
        let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    }
    Ok(0)
}

#[cfg(test)]
#[path = "attach_tests.rs"]
mod tests;
