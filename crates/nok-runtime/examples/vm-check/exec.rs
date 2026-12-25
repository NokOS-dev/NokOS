//! Commands in a running container (WBS 3.11): the helper's exec mode, and
//! connecting to a port in a sandbox's network for port forwarding.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio as StdStdio;
use std::time::{Duration, Instant};

use nok_runtime::config::Config;
use nok_runtime::sandbox::{NsKind, SandboxSpec};
use nok_runtime::{Container, Exit, Runtime, Sandboxes, Status, Stdio};
use rustix::io::Errno;
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, WaitIdStatus, getpgid, getpid, kill_process,
    kill_process_group, pidfd_open, pidfd_send_signal, waitid,
};
use rustix::thread::LinkNameSpaceType;

use crate::linux::{config, finish, helper, secured};

/// What the `exec-inspect` payload exits with.
pub const INSPECT_EXIT: i32 = 5;
const EXEC_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);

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
    with_exec_container(runtime, id, &config(id, "sleep"), checks)
}

pub fn owned_reaping(runtime: &Runtime) -> Result<(), String> {
    let id = "exec-reaping";
    with_exec_container(
        runtime,
        id,
        &secured(id, "sleep", 1000)?,
        |runtime, container| {
            check_owner(runtime, container, false)?;
            check_owner(runtime, container, true)
        },
    )
}

fn with_exec_container(
    runtime: &Runtime,
    id: &str,
    config: &Config,
    check: impl FnOnce(&Runtime, &Container) -> Result<(), String>,
) -> Result<(), String> {
    let mut container = runtime
        .create(id, config, Stdio::default())
        .map_err(|e| format!("create: {e}"))?;
    let checked = runtime
        .start(&mut container)
        .map_err(|e| format!("start: {e}"))
        .and_then(|()| check(runtime, &container));
    println!("runtime-check: exec stopping container init");
    let finished = stop_container(runtime, container);
    checked_and_cleaned(checked, finished)
}

fn checked_and_cleaned<T>(
    checked: Result<(), String>,
    cleanup: Result<T, String>,
) -> Result<T, String> {
    match (checked, cleanup) {
        (Err(check), Err(cleanup)) => Err(format!("{check}; cleanup: {cleanup}")),
        (check, cleanup) => check.and(cleanup),
    }
}

fn stop_container(runtime: &Runtime, mut container: Container) -> Result<(), String> {
    if runtime.status(&container) != Status::Stopped {
        runtime
            .kill(&container, Signal::KILL)
            .map_err(|e| format!("kill container init: {e}"))?;
    }
    wait_for("container init to exit", || {
        Ok((runtime.status(&container) == Status::Stopped).then_some(()))
    })
    .map_err(|e| {
        let pid = container.pid().as_raw_nonzero();
        let wchan = fs::read_to_string(format!("/proc/{pid}/wchan"));
        format!("{e}: init PID {pid}, wchan {wchan:?}")
    })?;
    let exit = runtime
        .wait(&mut container)
        .map_err(|e| format!("wait for container init: {e}"))?;
    finish(runtime, container)?;
    if exit != Exit::Signal(Signal::KILL.as_raw()) {
        return Err(format!("container init exit: {exit:?}"));
    }
    Ok(())
}

fn wait_for<T>(
    what: &str,
    mut check: impl FnMut() -> Result<Option<T>, String>,
) -> Result<T, String> {
    let started = Instant::now();
    loop {
        if let Some(value) = check()? {
            return Ok(value);
        }
        if started.elapsed() >= EXEC_WAIT {
            return Err(format!("timed out waiting for {what}"));
        }
        std::thread::sleep(POLL);
    }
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

    println!("runtime-check: exec pipes checked");
    let out = run(runtime, container, &["/bin/missing"])?;
    if out.status.code() != Some(127) || !out.stderr.contains("executable not found") {
        return Err(format!("missing: {:?} {:?}", out.status, out.stderr));
    }

    println!("runtime-check: exec missing command checked");
    let (code, text) = run_tty(runtime, container)?;
    if code != Some(INSPECT_EXIT) || !text.contains(&want) || !text.contains("ctty=1") {
        return Err(format!("tty: {code:?} {text:?}"));
    }

    println!("runtime-check: exec tty checked");
    terminated(runtime, container, Termination::Group(None))?;
    for failure in [PrepareFailure::StopHelper, PrepareFailure::OpenPidfd] {
        let result = terminated(runtime, container, Termination::Group(Some(failure)));
        if result != Err(failure.message().to_owned()) {
            return Err(format!(
                "expected {} with successful cleanup, got {result:?}",
                failure.message()
            ));
        }
        println!(
            "runtime-check: exec verified cleanup after {}",
            failure.message()
        );
    }
    terminated(runtime, container, Termination::HelperFirst)?;
    Ok(())
}

fn check_owner(runtime: &Runtime, container: &Container, cancel: bool) -> Result<(), String> {
    let mode = if cancel {
        "exec-reap-cancel"
    } else {
        "exec-reap-normal"
    };
    let args = ["check", "payload", mode].map(str::to_owned);
    let mut helper = runtime
        .exec_command(container, &args, false)
        .map_err(|e| format!("exec_command: {e}"))?
        .stdin(if cancel {
            StdStdio::piped()
        } else {
            StdStdio::null()
        })
        .stdout(if cancel {
            StdStdio::piped()
        } else {
            StdStdio::null()
        })
        .spawn()
        .map_err(|e| format!("spawn exec helper: {e}"))?;
    let ready = if cancel {
        (|| {
            use rustix::fs::{OFlags, fcntl_setfl};

            let ready = helper.stdout.take().ok_or("missing readiness pipe")?;
            fcntl_setfl(&ready, OFlags::NONBLOCK).map_err(|e| format!("readiness pipe: {e}"))?;
            wait_for("the cancellation probe to start its command", || {
                let mut marker = [0];
                match rustix::io::read(&ready, &mut marker) {
                    Ok(1) if marker == *b"R" => Ok(Some(())),
                    Err(Errno::AGAIN | Errno::INTR) => Ok(None),
                    other => Err(format!(
                        "cancellation readiness marker: {other:?} {marker:?}"
                    )),
                }
            })
        })()
    } else {
        Ok(())
    };
    // Only the caller has a write end. Close it even when readiness failed
    // so the probe can finish cleaning up its command.
    drop(helper.stdin.take());
    let expected = if cancel {
        128 + Signal::KILL.as_raw()
    } else {
        7
    };
    let waited = wait_for("the exec helper to report the probe result", || {
        helper
            .try_wait()
            .map_err(|e| format!("wait for exec helper: {e}"))
    })
    .and_then(|status| {
        if status.code() == Some(expected) {
            Ok(())
        } else {
            Err(format!(
                "{mode}: helper exit {status:?}, expected {expected}"
            ))
        }
    });
    checked_and_cleaned(ready, waited)?;
    println!("runtime-check: exec reaping {mode}: outer helper exit={expected}");
    Ok(())
}

/// Candidate command owner, run as a payload by the real non-TTY exec
/// helper. It starts a single direct child under the inherited credentials
/// and filter. Stdin EOF is a fixture-only cancellation request.
pub fn reap_payload(cancel: bool) -> Result<i32, String> {
    let security = fs::read_to_string("/proc/self/status").map_err(|e| e.to_string())?;
    if rustix::process::getuid().as_raw() != 1000
        || !security.lines().any(|line| line == "Seccomp:\t2")
        || !security.lines().any(|line| line == "NoNewPrivs:\t1")
    {
        return Err("reaping probe lacks the expected uid or security settings".to_owned());
    }
    let mode = if cancel { "sleep" } else { "exit7" };
    let mut child = std::process::Command::new("/bin/check")
        .args(["payload", mode])
        .stdin(StdStdio::null())
        .stdout(StdStdio::null())
        .spawn()
        .map_err(|e| format!("spawn owned command: {e}"))?;
    let pid = child.id();
    let requested = if cancel {
        let received = (|| {
            let mut ready = io::stdout().lock();
            ready
                .write_all(b"R")
                .and_then(|()| ready.flush())
                .map_err(|e| format!("signal readiness: {e}"))?;
            match io::stdin().read(&mut [0]) {
                Ok(0) => Ok(()),
                other => Err(format!("expected cancellation EOF, got {other:?}")),
            }
        })();
        let killed = child.kill().map_err(|e| format!("kill owned command: {e}"));
        checked_and_cleaned(received, killed)
    } else {
        Ok(())
    };
    let waited = wait_for("the owned command to be reaped", || {
        child
            .try_wait()
            .map_err(|e| format!("wait for owned command: {e}"))
    });
    let status = checked_and_cleaned(requested, waited)?;
    let code = match (cancel, status.code(), status.signal()) {
        (false, Some(7), _) => 7,
        (true, _, Some(signal)) if signal == Signal::KILL.as_raw() => 128 + signal,
        _ => {
            return Err(format!(
                "owned command {pid} exited unexpectedly: {status:?}"
            ));
        }
    };
    let scenario = if cancel { "cancel" } else { "normal" };
    eprintln!(
        "runtime-check: exec reaping {scenario}: payload owner waited for namespace pid={pid} status={status} uid=1000 seccomp=2 no_new_privs=1"
    );
    Ok(code)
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrepareFailure {
    StopHelper,
    OpenPidfd,
}

impl PrepareFailure {
    fn message(self) -> &'static str {
        match self {
            Self::StopHelper => "injected stop_helper failure",
            Self::OpenPidfd => "injected pidfd_open failure",
        }
    }
}

enum Termination {
    Group(Option<PrepareFailure>),
    HelperFirst,
}

/// Compare the existing group kill with killing just the helper. Stop the
/// helper while pinning its command, so it cannot reap it before dying.
/// The subreaper must reap the command before the PID namespace can exit.
fn terminated(
    runtime: &Runtime,
    container: &Container,
    termination: Termination,
) -> Result<(), String> {
    let args = ["check", "payload", "sleep"].map(str::to_owned);
    let mut child = runtime
        .exec_command(container, &args, false)
        .map_err(|e| format!("exec_command: {e}"))?
        .stdin(StdStdio::null())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let pid = Pid::from_child(&child);
    if getpgid(Some(pid)) != Ok(pid) {
        let _ = child.kill();
        wait_for("ungrouped exec helper to exit", || {
            child.try_wait().map_err(|e| format!("wait: {e}"))
        })?;
        return Err("the helper does not lead a process group".to_owned());
    }
    let procs = container.cgroup().join("cgroup.procs");
    let members = || {
        let text = fs::read_to_string(&procs).map_err(|e| format!("{}: {e}", procs.display()))?;
        text.lines()
            .map(|line| {
                line.parse::<i32>()
                    .ok()
                    .and_then(Pid::from_raw)
                    .ok_or_else(|| format!("invalid cgroup PID: {line:?}"))
            })
            .collect::<Result<Vec<_>, String>>()
    };
    let init = container.pid();
    // Identify the command while the original helper still owns it. Once
    // stopped, the helper cannot reap the command or replace its PID while
    // we open the pidfd. Keep this descriptor through the helper's death.
    let command = wait_for("exec command to join the cgroup", || {
        let pids = members()?;
        if pids.len() == 3 && pids.contains(&init) && pids.contains(&pid) {
            Ok(pids
                .into_iter()
                .find(|&member| member != init && member != pid))
        } else {
            Ok(None)
        }
    });
    let prepared = command.as_ref().map_err(Clone::clone).and_then(|&command| {
        if matches!(termination, Termination::Group(Some(PrepareFailure::StopHelper))) {
            return Err(PrepareFailure::StopHelper.message().to_owned());
        }
        stop_helper(pid)?;
        if matches!(termination, Termination::Group(Some(PrepareFailure::OpenPidfd))) {
            return Err(PrepareFailure::OpenPidfd.message().to_owned());
        }
        let command_pidfd = pidfd_open(command, PidfdFlags::empty())
            .map_err(|e| format!("open exec command pidfd: {e}"))?;
        let parent = parent_pid(command).map_err(|e| format!("read exec command status: {e}"))?;
        if parent != Some(pid) || getpgid(Some(command)) != Ok(pid) {
            return Err(format!(
                "exec command {command} is no longer a child in group {pid}"
            ));
        }
        if matches!(termination, Termination::HelperFirst) {
            let observed = waitid(
                WaitId::PidFd(command_pidfd.as_fd()),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            );
            if !matches!(observed, Err(Errno::CHILD)) {
                return Err(format!("command {command} wait before adoption: {observed:?}"));
            }
            println!(
                "runtime-check: exec reaping helper death before kill: command={command} parent={pid} wait=ECHILD"
            );
        }
        Ok((command, command_pidfd))
    });
    // Keep the helper waitable until all adopted commands are reaped. Its
    // unreaped PID reserves the process group ID throughout failure cleanup.
    let killed = if matches!(termination, Termination::HelperFirst) && prepared.is_ok() {
        println!("runtime-check: exec killing only helper {pid}");
        child.kill().map_err(|e| format!("kill helper: {e}"))
    } else {
        println!("runtime-check: exec killing group {pid}");
        kill_process_group(pid, Signal::KILL).map_err(|e| format!("kill group: {e}"))
    };
    if killed.is_err() {
        let _ = child.kill();
    }
    let exited = wait_for("exec helper to exit without reaping", || {
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Ok(status) => Ok(status),
            Err(Errno::INTR) => Ok(None),
            Err(e) => Err(format!("observe exec helper exit: {e}")),
        }
    });
    let helper_status = match exited {
        Ok(status) => status,
        Err(e) => {
            // The helper may still own the command. Do not release its PID
            // or try to reap an unidentified child in this state.
            return checked_and_cleaned(
                checked_and_cleaned(prepared.map(|_| ()), killed),
                Err(format!("exec helper cleanup incomplete: {e}")),
            );
        }
    };
    println!("runtime-check: exec helper exited: {helper_status:?}");
    let checked = checked_and_cleaned(
        prepared.and_then(|(command, command_pidfd)| {
            let fd = command_pidfd.as_fd();
            if matches!(termination, Termination::HelperFirst) {
                kill_after_adoption(command, fd)?;
            }
            check_adopted_command(command, fd)
        }),
        killed,
    )
    .and_then(|()| {
        if helper_status.terminating_signal() == Some(Signal::KILL.as_raw()) {
            Ok(())
        } else {
            Err(format!("after SIGKILL: helper {helper_status:?}"))
        }
    });
    // Even if stopping the helper or opening the command pidfd failed, the
    // group may contain an adopted zombie. Reap it before reaping the helper.
    let cleaned = if checked.is_err() {
        reap_failed_exec(pid, command.ok())
    } else {
        Ok(())
    };
    let helper_reaped = wait_for("exec helper to be reaped", || {
        child
            .try_wait()
            .map_err(|e| format!("reap exec helper: {e}"))
    })
    .map(|_| ());
    let checked = checked_and_cleaned(checked_and_cleaned(checked, cleaned), helper_reaped);
    let remaining = members().and_then(|left| {
        if left == [init] {
            Ok(())
        } else {
            Err(format!("unexpected processes left in the cgroup: {left:?}"))
        }
    });
    checked_and_cleaned(checked, remaining)?;
    if matches!(termination, Termination::HelperFirst) {
        println!(
            "runtime-check: exec reaping helper death: exact child reaped; only init in cgroup"
        );
    }
    Ok(())
}

fn kill_after_adoption(command: Pid, pidfd: BorrowedFd<'_>) -> Result<(), String> {
    let parent = parent_pid(command).map_err(|e| format!("read adopted command status: {e}"))?;
    let subreaper = getpid();
    if parent != Some(subreaper) {
        return Err(format!(
            "command {command} parent after helper death: {parent:?}"
        ));
    }
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    wait_for(
        "pidfd to name a live child after adoption",
        || match waitid(WaitId::PidFd(pidfd), options) {
            Ok(None) => Ok(Some(())),
            Err(Errno::INTR) => Ok(None),
            other => Err(format!("command {command} wait after adoption: {other:?}")),
        },
    )?;
    println!(
        "runtime-check: exec reaping helper death adopted: command={command} parent={subreaper} wait=live"
    );
    pidfd_send_signal(pidfd, Signal::KILL)
        .map_err(|e| format!("kill adopted exec command {command} by pidfd: {e}"))
}

fn parent_pid(pid: Pid) -> io::Result<Option<Pid>> {
    let status = fs::read_to_string(format!("/proc/{}/status", pid.as_raw_nonzero()))?;
    Ok(status.lines().find_map(|line| {
        line.strip_prefix("PPid:")
            .and_then(|value| value.trim().parse::<i32>().ok())
            .and_then(Pid::from_raw)
    }))
}

fn check_adopted_command(command: Pid, pidfd: BorrowedFd<'_>) -> Result<(), String> {
    // Observe the zombie without consuming its exit, then reap that exact
    // process using the pidfd captured before group termination.
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG;
    let observe = |options| -> Result<Option<WaitIdStatus>, String> {
        match waitid(WaitId::PidFd(pidfd), options) {
            Ok(status) => Ok(status),
            Err(Errno::INTR) => Ok(None),
            Err(e) => Err(format!("wait for adopted exec command {command}: {e}")),
        }
    };
    let adopted = wait_for("adopted exec command to exit", || {
        observe(options | WaitIdOptions::NOWAIT)
    })?;
    println!("runtime-check: exec adopted command {command}: {adopted:?}");
    let reaped = wait_for("adopted exec command to be reaped", || observe(options))?;
    wait_for(
        "reaped exec command to be no longer waitable",
        || match waitid(WaitId::PidFd(pidfd), options | WaitIdOptions::NOWAIT) {
            Err(Errno::CHILD) => Ok(Some(())),
            Err(Errno::INTR) => Ok(None),
            result => Err(format!(
                "exec command {command} is still waitable: {result:?}"
            )),
        },
    )?;
    println!("runtime-check: exec adopted command {command} reaped: wait=ECHILD");
    if adopted.terminating_signal() != Some(Signal::KILL.as_raw())
        || reaped.terminating_signal() != Some(Signal::KILL.as_raw())
    {
        return Err(format!(
            "after SIGKILL: command {adopted:?}, reaped {reaped:?}"
        ));
    }
    Ok(())
}

/// Failure-only cleanup in this single scenario. The group leader has exited
/// but has not been reaped, so its group ID cannot be reused. Find adopted
/// members even if preparation failed to identify or open a pidfd for them.
fn reap_failed_exec(group: Pid, command: Option<Pid>) -> Result<(), String> {
    // The fixture spawns exactly one command. If its PID is known and is
    // still in the reserved group, cleanup needs no additional pidfd or
    // procfs descriptor, even when pidfd_open failed with EMFILE.
    if let Some(pid) = command
        && getpgid(Some(pid)) == Ok(group)
    {
        return wait_for("known adopted exec command to be reaped", || {
            reap_failed_child(pid)
        });
    }
    wait_for("failed exec group to be cleaned up", || {
        let mut found = false;
        let processes = fs::read_dir("/proc").map_err(|e| format!("read /proc: {e}"))?;
        for entry in processes {
            let entry = entry.map_err(|e| format!("read /proc entry: {e}"))?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
                .and_then(Pid::from_raw)
            else {
                continue;
            };
            if pid == group || getpgid(Some(pid)) != Ok(group) {
                continue;
            }
            found = true;
            match parent_pid(pid) {
                Ok(Some(parent)) if parent == getpid() => {}
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("read parent of exec process {pid}: {e}")),
            }
            if getpgid(Some(pid)) == Ok(group) {
                let _ = reap_failed_child(pid)?;
            }
        }
        // Rescan after reaping, in case a member was newly reparented.
        Ok((!found).then_some(()))
    })
}

// No other thread waits for this test's command. The caller has verified its
// still-reserved group, and an adopted child cannot lose its PID before reap.
fn reap_failed_child(pid: Pid) -> Result<Option<()>, String> {
    match waitid(
        WaitId::Pid(pid),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
    ) {
        Ok(Some(status)) => {
            println!("runtime-check: exec failure cleanup reaped {pid}: {status:?}");
            Ok(Some(()))
        }
        Ok(None) => {
            // waitid confirmed this is still our child. If the group signal
            // did not end it, kill it individually before the next poll.
            match kill_process(pid, Signal::KILL) {
                Ok(()) | Err(Errno::SRCH) => Ok(None),
                Err(e) => Err(format!("kill adopted exec process {pid}: {e}")),
            }
        }
        Err(Errno::INTR) => Ok(None),
        Err(e) => Err(format!("reap adopted exec process {pid}: {e}")),
    }
}

fn stop_helper(pid: Pid) -> Result<(), String> {
    kill_process(pid, Signal::STOP).map_err(|e| format!("stop helper: {e}"))?;
    let options = WaitIdOptions::STOPPED
        | WaitIdOptions::EXITED
        | WaitIdOptions::NOHANG
        | WaitIdOptions::NOWAIT;
    wait_for("exec helper to stop", || {
        match waitid(WaitId::Pid(pid), options) {
            Ok(Some(status)) if status.stopped() => Ok(Some(())),
            Ok(Some(status)) => Err(format!("helper ended before SIGSTOP: {status:?}")),
            Ok(None) | Err(Errno::INTR) => Ok(None),
            Err(e) => Err(format!("wait for stopped helper: {e}")),
        }
    })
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
