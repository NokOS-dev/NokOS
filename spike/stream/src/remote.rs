//! remotecommand v4 (exec, attach) and portforward over a SPDY session, as
//! k8s.io/cri-streaming serves them. The "container" here is the spike's own
//! machine: commands run directly, without namespaces.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rustix::fs::{Mode, OFlags};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{ChildStdin, Command};
use tokio::sync::{broadcast, mpsc};

use crate::spdy::{Incoming, Sender, header};

#[derive(Clone, Debug)]
pub struct ExecOpts {
    pub cmd: Vec<String>,
    pub tty: bool,
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

/// Streams of one remotecommand session, by type.
type Streams = HashMap<String, Incoming>;

async fn wait_streams(
    new: &mut mpsc::Receiver<Incoming>,
    expected: usize,
) -> Result<Streams, String> {
    let mut got = Streams::new();
    let deadline = tokio::time::sleep(Duration::from_secs(30));
    tokio::pin!(deadline);
    while got.len() < expected {
        tokio::select! {
            s = new.recv() => {
                let Some(s) = s else { return Err("connection closed".into()) };
                let kind = header(&s.headers, "streamtype").unwrap_or("").to_owned();
                got.insert(kind, s);
            }
            _ = &mut deadline => return Err("timed out waiting for streams".into()),
        }
    }
    Ok(got)
}

fn expected(o: &ExecOpts) -> usize {
    1 + usize::from(o.stdin) + usize::from(o.stdout) + usize::from(o.stderr) + usize::from(o.tty)
}

/// The v4 error stream: a JSON metav1.Status.
fn status(code: Result<i32, String>) -> Vec<u8> {
    let v = match code {
        Ok(0) => json!({"metadata": {}, "status": "Success"}),
        Ok(c) => json!({
            "metadata": {},
            "status": "Failure",
            "message": format!("command terminated with non-zero exit code: {c}"),
            "reason": "NonZeroExitCode",
            "details": {"causes": [{"reason": "ExitCode", "message": c.to_string()}]},
        }),
        Err(e) => json!({
            "metadata": {},
            "status": "Failure",
            "message": format!("Internal error occurred: {e}"),
            "reason": "InternalError",
            "code": 500,
        }),
    };
    serde_json::to_vec(&v).unwrap_or_default()
}

async fn pump(mut from: impl AsyncRead + Unpin, to: Sender, id: u32) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match from.read(&mut buf).await {
            Ok(0) | Err(_) => break, // a pty gives EIO once the command is gone
            Ok(n) => {
                if !to.data(id, &buf[..n]).await {
                    break;
                }
            }
        }
    }
}

/// Sends the status, closes our streams and the session.
async fn finish(tx: &Sender, streams: &Streams, code: Result<i32, String>) {
    if let Some(e) = streams.get("error") {
        tx.data(e.id, &status(code)).await;
    }
    for s in streams.values() {
        tx.fin(s.id).await;
    }
    tx.go_away().await;
}

pub async fn exec(tx: Sender, mut new: mpsc::Receiver<Incoming>, o: ExecOpts) {
    let mut streams = match wait_streams(&mut new, expected(&o)).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("exec: {e}");
            return;
        }
    };
    let code = if o.tty {
        run_tty(&tx, &mut streams, &o).await
    } else {
        run_pipes(&tx, &mut streams, &o).await
    };
    eprintln!("exec {:?}: {:?}", o.cmd, code);
    finish(&tx, &streams, code).await;
}

fn exit_code(s: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))
}

async fn run_pipes(tx: &Sender, streams: &mut Streams, o: &ExecOpts) -> Result<i32, String> {
    let mut cmd = Command::new(&o.cmd[0]);
    cmd.args(&o.cmd[1..]).kill_on_drop(true);
    cmd.stdin(if o.stdin {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(if o.stdout {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stderr(if o.stderr {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", o.cmd[0]))?;

    let input = match (child.stdin.take(), streams.get_mut("stdin")) {
        (Some(mut w), Some(s)) => {
            let mut data = std::mem::replace(&mut s.data, mpsc::channel(1).1);
            Some(tokio::spawn(async move {
                while let Some(b) = data.recv().await {
                    if w.write_all(&b).await.is_err() {
                        break;
                    }
                }
            }))
        }
        _ => None,
    };
    let mut outputs = Vec::new();
    if let (Some(r), Some(s)) = (child.stdout.take(), streams.get("stdout")) {
        outputs.push(tokio::spawn(pump(r, tx.clone(), s.id)));
    }
    if let (Some(r), Some(s)) = (child.stderr.take(), streams.get("stderr")) {
        outputs.push(tokio::spawn(pump(r, tx.clone(), s.id)));
    }
    let st = child.wait().await.map_err(|e| e.to_string())?;
    for t in outputs {
        let _ = t.await;
    }
    if let Some(t) = input {
        t.abort();
    }
    Ok(exit_code(st))
}

async fn run_tty(tx: &Sender, streams: &mut Streams, o: &ExecOpts) -> Result<i32, String> {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).map_err(|e| e.to_string())?;
    grantpt(&master).map_err(|e| e.to_string())?;
    unlockpt(&master).map_err(|e| e.to_string())?;
    let name = ptsname(&master, Vec::new()).map_err(|e| e.to_string())?;
    let slave = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| e.to_string())?;
    let slave = std::fs::File::from(slave);

    // setsid(1) -c makes the pty the controlling terminal without unsafe code.
    let mut cmd = Command::new("setsid");
    cmd.arg("-c").args(&o.cmd).kill_on_drop(true);
    cmd.stdin(slave.try_clone().map_err(|e| e.to_string())?);
    cmd.stdout(slave.try_clone().map_err(|e| e.to_string())?);
    cmd.stderr(slave);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    drop(cmd); // closes our copies of the slave

    let resize_fd = rustix::io::dup(&master).map_err(|e| e.to_string())?;
    let write_fd = rustix::io::dup(&master).map_err(|e| e.to_string())?;
    let reader = tokio::fs::File::from_std(std::fs::File::from(master));
    let mut writer = tokio::fs::File::from_std(std::fs::File::from(write_fd));

    let mut tasks = Vec::new();
    if let Some(s) = streams.get_mut("resize") {
        let mut data = std::mem::replace(&mut s.data, mpsc::channel(1).1);
        tasks.push(tokio::spawn(async move {
            let mut buf = Vec::new();
            while let Some(b) = data.recv().await {
                buf.extend_from_slice(&b);
                let mut sizes = Vec::new();
                let used = {
                    let mut used = 0;
                    let mut it =
                        serde_json::Deserializer::from_slice(&buf).into_iter::<serde_json::Value>();
                    while let Some(Ok(v)) = it.next() {
                        used = it.byte_offset();
                        sizes.push(v);
                    }
                    used
                };
                buf.drain(..used);
                for v in sizes {
                    let w = v["Width"].as_u64().unwrap_or(0) as u16;
                    let h = v["Height"].as_u64().unwrap_or(0) as u16;
                    let size = Winsize {
                        ws_row: h,
                        ws_col: w,
                        ws_xpixel: 0,
                        ws_ypixel: 0,
                    };
                    let _ = tcsetwinsize(&resize_fd, size);
                }
            }
        }));
    }
    if let Some(s) = streams.get_mut("stdin") {
        let mut data = std::mem::replace(&mut s.data, mpsc::channel(1).1);
        tasks.push(tokio::spawn(async move {
            while let Some(b) = data.recv().await {
                if writer.write_all(&b).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        }));
    }
    let output = streams
        .get("stdout")
        .map(|s| tokio::spawn(pump(reader, tx.clone(), s.id)));
    let st = child.wait().await.map_err(|e| e.to_string())?;
    if let Some(t) = output {
        let _ = t.await;
    }
    for t in tasks {
        t.abort();
    }
    Ok(exit_code(st))
}

/// A long-running process that `attach` connects to.
#[derive(Debug)]
pub struct Container {
    stdin: tokio::sync::Mutex<ChildStdin>,
    out: broadcast::Sender<Bytes>,
}

impl Container {
    pub fn start() -> Arc<Container> {
        let mut child = Command::new("sh")
            .args(["-c", "while IFS= read -r l; do echo \"got $l\"; done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the attach container");
        let (out, _) = broadcast::channel(64);
        let stdout = child.stdout.take().expect("stdout");
        let c = Arc::new(Container {
            stdin: tokio::sync::Mutex::new(child.stdin.take().expect("stdin")),
            out: out.clone(),
        });
        tokio::spawn(async move {
            let _child = child;
            let mut r = stdout;
            let mut buf = vec![0u8; 4096];
            while let Ok(n) = r.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let _ = out.send(Bytes::copy_from_slice(&buf[..n]));
            }
        });
        c
    }
}

pub async fn attach(tx: Sender, mut new: mpsc::Receiver<Incoming>, o: ExecOpts, c: Arc<Container>) {
    let mut streams = match wait_streams(&mut new, expected(&o)).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("attach: {e}");
            return;
        }
    };
    let mut sub = c.out.subscribe();
    let output = streams.get("stdout").map(|s| {
        let (tx, id) = (tx.clone(), s.id);
        tokio::spawn(async move {
            while let Ok(b) = sub.recv().await {
                if !tx.data(id, &b).await {
                    break;
                }
            }
        })
    });
    if let Some(s) = streams.get_mut("stdin") {
        while let Some(b) = s.data.recv().await {
            if c.stdin.lock().await.write_all(&b).await.is_err() {
                break;
            }
        }
        // stdin closed by the client: let the last output through, then end.
        tokio::time::sleep(Duration::from_millis(500)).await;
    } else {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    if let Some(t) = output {
        t.abort();
    }
    finish(&tx, &streams, Ok(0)).await;
}

/// portforward.k8s.io: a pair of streams (error, data) per connection, tied by
/// the requestID header.
pub async fn port_forward(tx: Sender, mut new: mpsc::Receiver<Incoming>) {
    let errors: Arc<Mutex<HashMap<String, u32>>> = Arc::default();
    while let Some(s) = new.recv().await {
        let request = header(&s.headers, "requestid").unwrap_or("").to_owned();
        match header(&s.headers, "streamtype") {
            Some("error") => {
                errors.lock().unwrap().insert(request, s.id);
            }
            Some("data") => {
                let port = header(&s.headers, "port").and_then(|p| p.parse::<u16>().ok());
                let error = errors.lock().unwrap().remove(&request);
                tokio::spawn(forward(tx.clone(), s, port, error));
            }
            other => eprintln!("portforward: stream type {other:?}"),
        }
    }
}

async fn forward(tx: Sender, mut s: Incoming, port: Option<u16>, error: Option<u32>) {
    let conn = match port {
        Some(p) => TcpStream::connect(("127.0.0.1", p))
            .await
            .map_err(|e| e.to_string()),
        None => Err("no port header".to_owned()),
    };
    let tcp = match conn {
        Ok(t) => t,
        Err(e) => {
            if let Some(id) = error {
                tx.data(
                    id,
                    format!("error forwarding port {port:?}: {e}").as_bytes(),
                )
                .await;
                tx.fin(id).await;
            }
            tx.fin(s.id).await;
            return;
        }
    };
    let (r, mut w) = tcp.into_split();
    let mut data = std::mem::replace(&mut s.data, mpsc::channel(1).1);
    let up = tokio::spawn(async move {
        while let Some(b) = data.recv().await {
            if w.write_all(&b).await.is_err() {
                break;
            }
        }
        let _ = w.shutdown().await;
    });
    pump(r, tx.clone(), s.id).await;
    tx.fin(s.id).await;
    let _ = up.await;
    if let Some(id) = error {
        tx.fin(id).await;
    }
}
