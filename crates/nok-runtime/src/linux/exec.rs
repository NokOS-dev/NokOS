//! Running a command in a running container (CRI `Exec`, `ExecSync`; WBS
//! 3.11): `nokd runtime-init exec <dir> <cgroup> <pid> <start time>
//! <tty|pipes> <args>...`, a fresh single-threaded process.
//!
//! The helper joins the container's cgroup and, through a pidfd of its
//! init, all of its namespaces at once. A new PID namespace only takes the
//! children of the process that joins it, so the helper starts the command
//! with `std::process::Command` (no fork of its own, no new unsafe code)
//! after taking the container's user, capabilities and seccomp filter, and
//! waits for it. Its exit code is the command's, 128 + n for signal n;
//! 126 when the command could not start, 127 when it was not found, with
//! the reason on standard error. SIGTERM or SIGHUP to the helper kills the
//! command: the streaming server sends one when the client goes away.
//!
//! With `tty`, standard input is a pty's slave: the helper starts a session
//! and makes it the controlling terminal, which the command inherits (the
//! host has no setsid(1); ADR-018).

use std::fs;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus};

use nix::sched::CloneFlags;
use nix::sys::signal::{SigSet, Signal as NixSignal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use rustix::process::{Pid, PidfdFlags};

use super::{CONFIG, init};
use crate::config::{Config, NamespaceType, resolve_executable};

/// Exit code when the command could not be started.
pub const CANNOT_RUN: i32 = 126;
/// Exit code when the command was not found.
pub const NOT_FOUND: i32 = 127;

/// What `Runtime::exec_command` passes.
#[derive(Debug, PartialEq, Eq)]
struct Args<'a> {
    dir: &'a str,
    cgroup: &'a str,
    pid: i32,
    start_time: u64,
    tty: bool,
    command: &'a [String],
}

fn parse(args: &[String]) -> Option<Args<'_>> {
    let [dir, cgroup, pid, start_time, mode, command @ ..] = args else {
        return None;
    };
    let tty = match mode.as_str() {
        "tty" => true,
        "pipes" => false,
        _ => return None,
    };
    if command.is_empty() {
        return None;
    }
    Some(Args {
        dir,
        cgroup,
        pid: pid.parse().ok()?,
        start_time: start_time.parse().ok()?,
        tty,
        command,
    })
}

/// The arguments after `exec` for [`helper_main`].
pub(super) fn helper_args(
    dir: &str,
    cgroup: &str,
    pid: i32,
    start_time: u64,
    tty: bool,
    command: &[String],
) -> Vec<String> {
    let mut args = vec![
        dir.to_owned(),
        cgroup.to_owned(),
        pid.to_string(),
        start_time.to_string(),
        if tty { "tty" } else { "pipes" }.to_owned(),
    ];
    args.extend(command.iter().cloned());
    args
}

/// Runs the exec helper and returns its exit code (see the module).
///
/// Must be called first thing in a fresh process, before any thread
/// starts: joining a mount namespace needs a single thread.
pub fn helper_main(args: &[String]) -> i32 {
    let Some(args) = parse(args) else {
        eprintln!(
            "usage: runtime-init exec <dir> <cgroup> <pid> <start time> <tty|pipes> <args>..."
        );
        return CANNOT_RUN;
    };
    match run(&args) {
        Ok(code) => code,
        Err((code, reason)) => {
            eprintln!("exec: {reason}");
            code
        }
    }
}

type Failure = (i32, String);

fn cannot(reason: String) -> Failure {
    (CANNOT_RUN, reason)
}

fn run(args: &Args<'_>) -> Result<i32, Failure> {
    // Read from the host's mount namespace, before joining the container's.
    let json = fs::read(format!("{}/{CONFIG}", args.dir))
        .map_err(|e| cannot(format!("read {CONFIG}: {e}")))?;
    let config: Config =
        serde_json::from_slice(&json).map_err(|e| cannot(format!("parse {CONFIG}: {e}")))?;
    let pid = Pid::from_raw(args.pid).ok_or_else(|| cannot(format!("bad pid {}", args.pid)))?;
    let pidfd = rustix::process::pidfd_open(pid, PidfdFlags::empty())
        .map_err(|e| cannot(format!("the container's process {pid}: {e}")))?;
    // The pidfd names that process for good; check it is still the init.
    let start_time = nok_common::proc_stat::read_start_time(args.pid.unsigned_abs());
    if start_time != Some(args.start_time) {
        return Err(cannot("the container's process has ended".to_owned()));
    }
    fs::write(format!("{}/cgroup.procs", args.cgroup), "0")
        .map_err(|e| cannot(format!("join cgroup {}: {e}", args.cgroup)))?;
    nix::sched::setns(&pidfd, namespaces(&config))
        .map_err(|e| cannot(format!("join the container's namespaces: {e}")))?;
    // Now inside the container's root.
    rustix::process::chdir(config.process.cwd.as_str())
        .map_err(|e| cannot(format!("working directory {}: {e}", config.process.cwd)))?;
    if args.tty {
        rustix::process::setsid().map_err(|e| cannot(format!("setsid: {e}")))?;
        rustix::process::ioctl_tiocsctty(std::io::stdin().as_fd())
            .map_err(|e| cannot(format!("controlling terminal: {e}")))?;
    }
    let name = &args.command[0];
    let executable = resolve_executable(name, config.path_var(), is_executable)
        .ok_or_else(|| (NOT_FOUND, format!("executable not found: {name}")))?;

    // Signals come through a descriptor; the command starts with none
    // blocked (std resets the mask in the child).
    let mut mask = SigSet::empty();
    for signal in [
        NixSignal::SIGCHLD,
        NixSignal::SIGTERM,
        NixSignal::SIGHUP,
        NixSignal::SIGINT,
        NixSignal::SIGQUIT,
    ] {
        mask.add(signal);
    }
    mask.thread_block()
        .map_err(|e| cannot(format!("block signals: {e}")))?;
    let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC)
        .map_err(|e| cannot(format!("signalfd: {e}")))?;
    init::close_others_on_exec().map_err(cannot)?;
    init::lock_down(&config).map_err(cannot)?;

    let mut command = Command::new(&executable);
    command.arg0(name).args(&args.command[1..]).env_clear();
    for entry in &config.process.env {
        if let Some((key, value)) = entry.split_once('=') {
            command.env(key, value);
        }
    }
    let child = command
        .spawn()
        .map_err(|e| cannot(format!("start {executable}: {e}")))?;
    wait(child, &signals)
}

/// The container's namespaces: every kind its configuration lists, new or
/// joined, is now its init's.
fn namespaces(config: &Config) -> CloneFlags {
    let mut flags = CloneFlags::empty();
    for ns in &config.linux.namespaces {
        flags |= match ns.typ {
            NamespaceType::Pid => CloneFlags::CLONE_NEWPID,
            NamespaceType::Network => CloneFlags::CLONE_NEWNET,
            NamespaceType::Mount => CloneFlags::CLONE_NEWNS,
            NamespaceType::Ipc => CloneFlags::CLONE_NEWIPC,
            NamespaceType::Uts => CloneFlags::CLONE_NEWUTS,
            NamespaceType::Cgroup => CloneFlags::CLONE_NEWCGROUP,
        };
    }
    flags
}

fn is_executable(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Waits for the command; SIGTERM and SIGHUP kill it. The others are only
/// taken off the queue: a terminal's ^C reaches the command itself.
fn wait(mut child: Child, signals: &SignalFd) -> Result<i32, Failure> {
    loop {
        if let Some(status) = child.try_wait().map_err(|e| cannot(format!("wait: {e}")))? {
            return Ok(code(status));
        }
        match signals.read_signal() {
            Ok(Some(info)) => {
                let signal = i32::try_from(info.ssi_signo).unwrap_or_default();
                if signal == NixSignal::SIGTERM as i32 || signal == NixSignal::SIGHUP as i32 {
                    let _ = child.kill();
                }
            }
            Ok(None) | Err(nix::errno::Errno::EINTR) => {}
            Err(e) => return Err(cannot(format!("read signals: {e}"))),
        }
    }
}

fn code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_args_parse_back() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "echo hi".to_owned()];
        let args = helper_args("/run/c", "/sys/fs/cgroup/c", 42, 7, true, &command);
        assert_eq!(
            parse(&args),
            Some(Args {
                dir: "/run/c",
                cgroup: "/sys/fs/cgroup/c",
                pid: 42,
                start_time: 7,
                tty: true,
                command: &command,
            })
        );
    }

    #[test]
    fn bad_helper_args_are_refused() {
        let args = helper_args("/d", "/c", 1, 2, false, &[]);
        assert_eq!(parse(&args), None, "no command");
        let mut args = helper_args("/d", "/c", 1, 2, false, &["true".to_owned()]);
        args[4] = "maybe".to_owned();
        assert_eq!(parse(&args), None);
        args[4] = "pipes".to_owned();
        args[2] = "x".to_owned();
        assert_eq!(parse(&args), None);
    }

    #[test]
    fn codes_follow_the_shell() {
        assert_eq!(code(ExitStatus::from_raw(3 << 8)), 3);
        assert_eq!(code(ExitStatus::from_raw(9)), 137);
    }
}
