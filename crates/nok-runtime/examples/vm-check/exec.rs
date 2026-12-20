//! Commands in a running container (WBS 3.11): the helper's exec mode, and
//! connecting to a port in a sandbox's network for port forwarding.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio as StdStdio;
use std::time::{Duration, Instant};

use nok_runtime::sandbox::{NsKind, SandboxSpec};
use nok_runtime::{Container, Runtime, Sandboxes, Stdio};
use rustix::process::Signal;
use rustix::thread::LinkNameSpaceType;

use crate::linux::{config, finish, helper};

/// What the `exec-inspect` payload exits with.
pub const INSPECT_EXIT: i32 = 5;

/// Inside the container: the PID namespace, user, directory, blocked
/// signals and controlling terminal of an exec'd process.
pub fn inspect() -> i32 {
    let pidns = fs::metadata("/proc/self/ns/pid").map_or(0, |m| m.ino());
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let sigblk = status
        .lines()
        .find_map(|l| l.strip_prefix("SigBlk:"))
        .unwrap_or("?")
        .trim()
        .to_owned();
    let stat = fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // After the command name: state, ppid, pgrp, session, tty_nr.
    let tty = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(4))
        .unwrap_or("?")
        .to_owned();
    let cwd = std::env::current_dir().map_or("?".into(), |p| p.display().to_string());
    println!(
        "pidns={pidns} uid={} cwd={cwd} sigblk={sigblk} ctty={}",
        rustix::process::getuid().as_raw(),
        u8::from(tty != "0")
    );
    INSPECT_EXIT
}

/// A sleeping container; exec into it in every way, then remove it.
pub fn exec(runtime: &Runtime) -> Result<(), String> {
    let id = "execd";
    let mut container = runtime
        .create(id, &config(id, "sleep"), Stdio::default())
        .map_err(|e| format!("create: {e}"))?;
    let checked = runtime
        .start(&mut container)
        .map_err(|e| format!("start: {e}"))
        .and_then(|()| checks(runtime, &container));
    let _ = runtime.kill(&container, Signal::KILL);
    let _ = runtime.wait(&mut container);
    let finished = finish(runtime, container);
    checked.and(finished)
}

fn checks(runtime: &Runtime, container: &Container) -> Result<(), String> {
    let ns = format!("/proc/{}/ns/pid", container.pid().as_raw_nonzero());
    let pidns = fs::metadata(&ns).map_err(|e| format!("{ns}: {e}"))?.ino();
    let want = format!("pidns={pidns} uid=1000 cwd=/home sigblk=0000000000000000");

    let out = run(runtime, container, &["check", "payload", "exec-inspect"])?;
    if out.status.code() != Some(INSPECT_EXIT) || !out.stdout.starts_with(&want) {
        return Err(format!(
            "pipes: {:?} {:?}, want {want:?}",
            out.status, out.stdout
        ));
    }
    if !out.stdout.contains("ctty=0") {
        return Err(format!(
            "a controlling terminal without tty: {:?}",
            out.stdout
        ));
    }

    let out = run(runtime, container, &["/bin/missing"])?;
    if out.status.code() != Some(127) || !out.stderr.contains("executable not found") {
        return Err(format!("missing: {:?} {:?}", out.status, out.stderr));
    }

    let (code, text) = run_tty(runtime, container)?;
    if code != Some(INSPECT_EXIT) || !text.contains(&want) || !text.contains("ctty=1") {
        return Err(format!("tty: {code:?} {text:?}"));
    }

    terminated(runtime, container)
}

struct Output {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

fn run(runtime: &Runtime, container: &Container, args: &[&str]) -> Result<Output, String> {
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let out = runtime
        .exec_command(container, &args, false)
        .map_err(|e| format!("exec_command: {e}"))?
        .stdin(StdStdio::null())
        .output()
        .map_err(|e| format!("run the helper: {e}"))?;
    Ok(Output {
        status: out.status,
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// The inspect payload on a pty; returns its exit code and output.
fn run_tty(runtime: &Runtime, container: &Container) -> Result<(Option<i32>, String), String> {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .map_err(|e| format!("openpt: {e}"))?;
    grantpt(&master).map_err(|e| format!("grantpt: {e}"))?;
    unlockpt(&master).map_err(|e| format!("unlockpt: {e}"))?;
    let name = ptsname(&master, Vec::new()).map_err(|e| format!("ptsname: {e}"))?;
    let slave: OwnedFd = rustix::fs::open(
        name.as_c_str(),
        rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NOCTTY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| format!("open the slave: {e}"))?;
    let args = ["check", "payload", "exec-inspect"].map(str::to_owned);
    let mut command = runtime
        .exec_command(container, &args, true)
        .map_err(|e| format!("exec_command: {e}"))?;
    let dup = |fd: &OwnedFd| fd.try_clone().map_err(|e| format!("dup: {e}"));
    command
        .stdin(dup(&slave)?)
        .stdout(dup(&slave)?)
        .stderr(slave);
    let mut child = command.spawn().map_err(|e| format!("spawn: {e}"))?;
    drop(command);
    let status = child.wait().map_err(|e| format!("wait: {e}"))?;
    // Everything written is in the master's buffer; EIO once it is read.
    let mut text = Vec::new();
    let _ = fs::File::from(master).read_to_end(&mut text);
    Ok((status.code(), String::from_utf8_lossy(&text).into_owned()))
}

/// SIGKILL to the helper's process group ends the command too: the
/// container's cgroup holds only its init again.
fn terminated(runtime: &Runtime, container: &Container) -> Result<(), String> {
    let args = ["check", "payload", "sleep"].map(str::to_owned);
    let mut child: std::process::Child = runtime
        .exec_command(container, &args, false)
        .map_err(|e| format!("exec_command: {e}"))?
        .stdin(StdStdio::null())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let procs = container.cgroup().join("cgroup.procs");
    let count = || fs::read_to_string(&procs).map_or(0, |t| t.lines().count());
    let started = Instant::now();
    // The init, the helper and the command.
    while count() < 3 && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid = rustix::process::Pid::from_child(&child);
    if rustix::process::getpgid(Some(pid)) != Ok(pid) {
        return Err("the helper does not lead a process group".to_owned());
    }
    rustix::process::kill_process_group(pid, Signal::KILL).map_err(|e| format!("kill: {e}"))?;
    let status = child.wait().map_err(|e| format!("wait: {e}"))?;
    if status.signal() != Some(9) {
        return Err(format!("after SIGKILL: {status:?}"));
    }
    // A process leaves the cgroup as it ends, before anyone reaps it.
    let started = Instant::now();
    while count() > 1 && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = count();
    if left != 1 {
        return Err(format!("{left} processes left in the cgroup"));
    }
    Ok(())
}

/// A listener in a sandbox's network namespace is reached through
/// `Sandboxes::connect`, and not from the host.
pub fn connect() -> Result<(), String> {
    let sandboxes = Sandboxes::new("/run/runtime-check/forward", helper());
    sandboxes.prepare().map_err(|e| format!("prepare: {e}"))?;
    let spec = SandboxSpec {
        network: true,
        ..SandboxSpec::default()
    };
    sandboxes
        .create("pod", &spec)
        .map_err(|e| format!("create sandbox: {e}"))?;
    let checked = forward(&sandboxes);
    let removed = sandboxes
        .remove("pod")
        .map_err(|e| format!("remove sandbox: {e}"));
    checked.and(removed)
}

fn forward(sandboxes: &Sandboxes) -> Result<(), String> {
    let netns = fs::File::open(sandboxes.ns_path("pod", NsKind::Net))
        .map_err(|e| format!("open the namespace: {e}"))?;
    // Bound from a thread in the Pod's network; the listener stays there.
    let listener = std::thread::spawn(move || {
        rustix::thread::move_into_link_name_space(netns.as_fd(), Some(LinkNameSpaceType::Network))
            .map_err(|e| format!("join: {e}"))?;
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind: {e}"))
    })
    .join()
    .map_err(|_| "the binding thread panicked".to_owned())??;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let server = std::thread::spawn(move || -> Result<(), String> {
        let (mut conn, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
        let mut ping = [0u8; 4];
        conn.read_exact(&mut ping)
            .map_err(|e| format!("read: {e}"))?;
        conn.write_all(b"pong").map_err(|e| format!("write: {e}"))
    });
    let mut conn = sandboxes
        .connect("pod", port)
        .map_err(|e| format!("connect: {e}"))?;
    conn.write_all(b"ping").map_err(|e| format!("write: {e}"))?;
    let mut pong = [0u8; 4];
    conn.read_exact(&mut pong)
        .map_err(|e| format!("read: {e}"))?;
    server
        .join()
        .map_err(|_| "the server thread panicked".to_owned())??;
    if &pong != b"pong" {
        return Err(format!("got {pong:?}"));
    }
    if TcpStream::connect(("127.0.0.1", port)).is_ok() {
        return Err(format!("port {port} is open on the host too"));
    }
    Ok(())
}
