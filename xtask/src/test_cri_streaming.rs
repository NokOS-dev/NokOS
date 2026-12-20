//! The streaming checks of `cargo xtask test cri` (WBS 3.11): crictl exec
//! (pipes, exit code, stdin, tty and window size), exec --sync (output,
//! exit code, time limit), attach and port-forward against a Pod and
//! containers of the host backends ([`crate::test_cri_fake`]).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::util;

/// Hard limit for one crictl call.
const LIMIT: &str = "30";

struct Crictl<'a> {
    crictl: &'a Path,
    config: &'a Path,
}

impl Crictl<'_> {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("timeout");
        cmd.args(["-k", "5", LIMIT])
            .arg(self.crictl)
            .arg("--config")
            .arg(self.config)
            .args(args);
        cmd
    }

    /// Runs crictl with `input` on its standard input; whether it
    /// succeeded, and its output and errors together.
    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<(bool, String)> {
        let mut cmd = self.command(args);
        cmd.stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("run {}", util::render(&cmd)))?;
        if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin.write_all(data)?;
        }
        let out = child.wait_with_output()?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok((out.status.success(), text))
    }

    /// Runs crictl, which must succeed; its standard output, trimmed
    /// (warnings go to standard error).
    fn ok(&self, args: &[&str]) -> Result<String> {
        let out = self
            .command(args)
            .stdin(Stdio::null())
            .output()
            .context("run crictl")?;
        if !out.status.success() {
            bail!(
                "crictl {}: failed\n{}{}",
                args.join(" "),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}

fn expect(name: &str, ok: bool, want_ok: bool, text: &str, want: &[&str]) -> Result<()> {
    if ok != want_ok {
        bail!("crictl {name}: success {ok}, expected {want_ok}\n{text}");
    }
    if let Some(missing) = want.iter().find(|w| !text.contains(*w)) {
        bail!("crictl {name}: {missing:?} not in the output\n{text}");
    }
    println!("crictl {name}: ok");
    Ok(())
}

/// Runs every check; the Pod is removed afterwards. Returns how many ran.
pub fn run(crictl: &Path, config: &Path, work: &Path) -> Result<usize> {
    let c = Crictl { crictl, config };
    let pod_json = work.join("pod.json");
    std::fs::write(
        &pod_json,
        format!(
            r#"{{"metadata":{{"name":"stream","namespace":"default","uid":"stream-uid","attempt":0}},
"log_directory":"{}","linux":{{"security_context":{{"namespace_options":{{"network":2,"pid":1}}}}}}}}"#,
            work.join("pods").display()
        ),
    )?;
    let sleeper_json = work.join("sleeper.json");
    std::fs::write(
        &sleeper_json,
        r#"{"metadata":{"name":"sleeper"},"image":{"image":"host"},
"command":["sh","-c","echo started; exec sleep 600"],"log_path":"sleeper.log"}"#,
    )?;
    let reader_json = work.join("reader.json");
    std::fs::write(
        &reader_json,
        r#"{"metadata":{"name":"reader"},"image":{"image":"host"},
"command":["sh","-c","read l; echo \"got $l\""],"stdin":true,"stdin_once":true,"log_path":"reader.log"}"#,
    )?;
    let pod = c.ok(&["runp", &pod_json.to_string_lossy()])?;
    let checked = checks(&c, &pod, &pod_json, &sleeper_json, &reader_json);
    let removed = c.ok(&["rmp", "-f", &pod]);
    let count = checked?;
    removed?;
    Ok(count)
}

fn checks(c: &Crictl, pod: &str, pod_json: &Path, sleeper: &Path, reader: &Path) -> Result<usize> {
    let create = |json: &Path| {
        c.ok(&[
            "create",
            pod,
            &json.to_string_lossy(),
            &pod_json.to_string_lossy(),
        ])
    };
    let sleeper = create(sleeper)?;
    let reader = create(reader)?;
    c.ok(&["start", &sleeper])?;
    c.ok(&["start", &reader])?;
    let s = sleeper.as_str();

    let (ok, text) = c.run(&["exec", s, "echo", "hello"], None)?;
    expect("exec", ok, true, &text, &["hello"])?;
    let (ok, text) = c.run(&["exec", s, "sh", "-c", "echo oops >&2; exit 3"], None)?;
    expect("exec exit code", ok, false, &text, &["oops", "exit code 3"])?;
    let (ok, text) = c.run(&["exec", "-i", s, "cat"], Some(b"abc\n"))?;
    expect("exec -i", ok, true, &text, &["abc"])?;
    let (ok, text) = c.run(&["exec", "--sync", s, "sh", "-c", "echo ok-sync"], None)?;
    expect("exec --sync", ok, true, &text, &["ok-sync"])?;
    let (ok, text) = c.run(&["exec", "--sync", s, "sh", "-c", "exit 4"], None)?;
    expect("exec --sync exit code", ok, false, &text, &["4"])?;
    let started = Instant::now();
    let (ok, text) = c.run(
        &["exec", "--sync", "--timeout", "1", s, "sleep", "20"],
        None,
    )?;
    expect("exec --sync --timeout", ok, false, &text, &["timed out"])?;
    if started.elapsed() > Duration::from_secs(10) {
        bail!("exec --sync --timeout took {:?}", started.elapsed());
    }
    tty(c, s)?;
    attach(c, &reader)?;
    port_forward(c, pod)?;
    Ok(9)
}

/// `exec -it` in a terminal from script(1), with its window size. timeout
/// needs --foreground, or the kernel stops crictl (SIGTTOU) when it makes
/// the terminal raw (3.2 spike).
fn tty(c: &Crictl, sleeper: &str) -> Result<()> {
    let inner = format!(
        "stty rows 30 cols 100; timeout --foreground -k 5 {LIMIT} {} --config {} exec -it {sleeper} sh -c 'stty size'",
        c.crictl.display(),
        c.config.display()
    );
    let out = Command::new("script")
        .args(["-qec", &inner, "/dev/null"])
        .stdin(Stdio::null())
        .output()
        .context("run script(1)")?;
    let text = String::from_utf8_lossy(&out.stdout).replace('\r', "");
    expect("exec -it", out.status.success(), true, &text, &["30 100"])
}

/// The reader container prints what it reads once, then ends; attach
/// gets its line and ends with it.
fn attach(c: &Crictl, reader: &str) -> Result<()> {
    let (ok, text) = c.run(&["attach", "-i", reader], Some(b"hello\n"))?;
    expect("attach -i", ok, true, &text, &["got hello"])
}

/// A free local port.
fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// An echo server on the host, which a host-network Pod reaches.
fn echo_server() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut conn = conn;
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n @ 1..) = conn.read(&mut buf) {
                    if conn.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    Ok(port)
}

fn connect_soon(port: u16) -> Result<TcpStream> {
    let started = Instant::now();
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(conn) => return Ok(conn),
            Err(e) if started.elapsed() > Duration::from_secs(10) => {
                bail!("port-forward did not listen on {port}: {e}")
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn forwarder(c: &Crictl, pod: &str, local: u16, remote: u16) -> Result<Child> {
    Ok(
        c.command(&["port-forward", pod, &format!("{local}:{remote}")])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    )
}

/// Ends a forwarder: SIGTERM to timeout(1), which passes it on to crictl.
fn stop(child: Child) -> String {
    // The shell's kill: the builder has no kill(1).
    let _ = Command::new("sh")
        .args(["-c", &format!("kill {}", child.id())])
        .status();
    child
        .wait_with_output()
        .map(|out| {
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
        .unwrap_or_default()
}

fn port_forward(c: &Crictl, pod: &str) -> Result<()> {
    let remote = echo_server()?;
    let local = free_port()?;
    let child = forwarder(c, pod, local, remote)?;
    let echoed = (|| -> Result<Vec<u8>> {
        let mut conn = connect_soon(local)?;
        conn.set_read_timeout(Some(Duration::from_secs(10)))?;
        let payload: Vec<u8> = (0..1_000_000u32).map(|n| (n % 253) as u8).collect();
        let mut writer = conn.try_clone()?;
        let sending = payload.clone();
        let sender = std::thread::spawn(move || writer.write_all(&sending));
        let mut got = vec![0u8; payload.len()];
        conn.read_exact(&mut got)?;
        sender
            .join()
            .map_err(|_| anyhow::anyhow!("the sender panicked"))??;
        if got != payload {
            bail!("the echo differs");
        }
        Ok(got)
    })();
    let log = stop(child);
    echoed.with_context(|| format!("crictl port-forward:\n{log}"))?;
    println!("crictl port-forward: ok");

    // Nothing listens behind this one: crictl shows our error.
    let closed = free_port()?;
    let local = free_port()?;
    let child = forwarder(c, pod, local, closed)?;
    if let Ok(mut conn) = connect_soon(local) {
        conn.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut buf = [0u8; 16];
        let _ = conn.read(&mut buf);
    }
    std::thread::sleep(Duration::from_millis(500));
    let log = stop(child);
    expect(
        "port-forward, nothing listening",
        true,
        true,
        &log,
        &["error forwarding port"],
    )
}
