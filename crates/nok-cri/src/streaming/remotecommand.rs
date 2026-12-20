//! remotecommand `v4.channel.k8s.io` (exec and attach) over a SPDY session,
//! as k8s.io/kubelet's cri-streaming server speaks it: the client opens one
//! stream per channel, told apart by the `streamtype` header, and the
//! server ends by writing a `metav1.Status` to the error stream.

use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;

use super::spdy::{Incoming, Sender, header};

pub const PROTOCOL: &str = "v4.channel.k8s.io";

/// How long the client may take to open its streams.
pub const STREAMS_TIMEOUT: Duration = Duration::from_secs(30);

/// The channels a request asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wanted {
    pub stdin: bool,
    pub stdout: bool,
    /// Never with a tty: the tty carries both outputs.
    pub stderr: bool,
    pub tty: bool,
}

impl Wanted {
    /// Streams the client opens: error, the outputs and input asked for,
    /// and resize with a tty.
    fn count(self) -> usize {
        1 + usize::from(self.stdin)
            + usize::from(self.stdout)
            + usize::from(self.stderr && !self.tty)
            + usize::from(self.tty)
    }
}

/// The open streams of one session.
#[derive(Debug)]
pub struct Streams {
    pub error: u32,
    pub stdin: Option<Incoming>,
    pub stdout: Option<u32>,
    pub stderr: Option<u32>,
    pub resize: Option<Incoming>,
    /// Every stream ID, to close them at the end.
    ids: Vec<u32>,
}

/// Waits for the streams `wanted` needs. A stream of an unknown type, or a
/// second one of a type, fails the session.
pub async fn accept(
    new: &mut mpsc::Receiver<Incoming>,
    wanted: Wanted,
    timeout: Duration,
) -> Result<Streams, String> {
    let mut error = None;
    let mut stdin = None;
    let mut stdout = None;
    let mut stderr = None;
    let mut resize = None;
    let mut ids = Vec::new();
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    while ids.len() < wanted.count() {
        let stream = tokio::select! {
            stream = new.recv() => stream.ok_or("the connection closed")?,
            () = &mut deadline => return Err("timed out waiting for streams".to_owned()),
        };
        let id = stream.id;
        let kind = header(&stream.headers, "streamtype").unwrap_or_default();
        let duplicate = match kind {
            "error" => error.replace(id).is_some(),
            "stdin" if wanted.stdin => stdin.replace(stream).is_some(),
            "stdout" if wanted.stdout => stdout.replace(id).is_some(),
            "stderr" if wanted.stderr && !wanted.tty => stderr.replace(id).is_some(),
            "resize" if wanted.tty => resize.replace(stream).is_some(),
            other => return Err(format!("unexpected stream type {other:?}")),
        };
        if duplicate {
            return Err("a stream type was opened twice".to_owned());
        }
        ids.push(id);
    }
    Ok(Streams {
        error: error.ok_or("no error stream")?,
        stdin,
        stdout,
        stderr,
        resize,
        ids,
    })
}

/// The error stream's `metav1.Status` for an exit code, or for a failure
/// before or while running.
pub fn status(code: &Result<i32, String>) -> Vec<u8> {
    let v = match code {
        Ok(0) => json!({"metadata": {}, "status": "Success"}),
        Ok(c) => json!({
            "metadata": {},
            "status": "Failure",
            "message": format!("command terminated with non-zero exit code {c}"),
            "reason": "NonZeroExitCode",
            "details": {"causes": [{"reason": "ExitCode", "message": c.to_string()}]},
        }),
        Err(e) => json!({
            "metadata": {},
            "status": "Failure",
            "message": e,
            "reason": "InternalError",
            "code": 500,
        }),
    };
    serde_json::to_vec(&v).unwrap_or_default()
}

/// Writes the status, closes our half of every stream and ends the session.
pub async fn finish(tx: &Sender, streams: &Streams, code: Result<i32, String>) {
    tx.data(streams.error, &status(&code)).await;
    for id in &streams.ids {
        tx.fin(*id).await;
    }
    tx.go_away().await;
}

/// A terminal size from the resize stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: u16,
    pub height: u16,
}

/// Most bytes of resize JSON kept while waiting for the end of an object.
const MAX_RESIZE: usize = 4096;

/// Takes the complete `{"Width":…,"Height":…}` objects off the front of
/// `buf`, which holds what the resize stream sent so far. Garbage empties
/// the buffer.
pub fn sizes(buf: &mut Vec<u8>) -> Vec<Size> {
    let mut out = Vec::new();
    let mut used = 0;
    let mut values = serde_json::Deserializer::from_slice(buf).into_iter::<serde_json::Value>();
    loop {
        match values.next() {
            Some(Ok(v)) => {
                used = values.byte_offset();
                let dimension = |name: &str| {
                    v.get(name)
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|n| u16::try_from(n).ok())
                };
                if let (Some(width), Some(height)) = (dimension("Width"), dimension("Height")) {
                    out.push(Size { width, height });
                }
            }
            Some(Err(e)) if e.is_eof() => break,
            Some(Err(_)) => {
                used = buf.len();
                break;
            }
            None => break,
        }
    }
    buf.drain(..used);
    if buf.len() > MAX_RESIZE {
        buf.clear();
    }
    out
}

#[cfg(test)]
#[path = "remotecommand_tests.rs"]
mod tests;
