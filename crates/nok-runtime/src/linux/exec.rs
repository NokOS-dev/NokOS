//! Running a command in a running container (CRI `Exec`, `ExecSync`; WBS
//! 3.11): `nokd runtime-init exec <dir> <cgroup> <pid> <start time>
//! <tty|pipes|sync> <args>...`, a fresh single-threaded process.
//!
//! The helper joins the container's cgroup and, through a pidfd of its
//! init, all of its namespaces at once. A new PID namespace only takes the
//! children of the process that joins it, so the helper starts the command
//! after taking the container's user, capabilities and seccomp filter,
//! and waits for it. Streaming uses `std::process::Command`; ExecSync
//! uses the same fresh-helper fork boundary as container init. Its exit code
//! is the command's, 128 + n for signal n, 126 when the command could not
//! start, or 127 when it was not found.
//!
//! A streaming helper leads the command's process group so a stream closure
//! can kill both. The supervised ExecSync helper starts a private session
//! to bind registration to that request and waits for its direct command.
//!
//! With `tty`, standard input is a pty's slave: the helper starts a session
//! and makes it the controlling terminal, which the command inherits (the
//! host has no setsid(1); ADR-018). A terminal's ^C and ^\ reach the whole
//! foreground group, so the helper blocks SIGINT and SIGQUIT, except while
//! it starts the command: std passes the signal mask on to children.

mod supervised;

use std::fs;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};

use nix::sched::CloneFlags;
use nix::sys::signal::{SigSet, Signal as NixSignal};
use rustix::process::{Pid, PidfdFlags};

use super::{CONFIG, helper::FreshHelper, init};
use crate::config::{Config, NamespaceType, resolve_executable};

/// Exit code when the command could not be started.
pub const CANNOT_RUN: i32 = 126;
/// Exit code when the command was not found.
pub const NOT_FOUND: i32 = 127;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Tty,
    Pipes,
    Sync,
}

impl Mode {
    fn arg(self) -> &'static str {
        match self {
            Self::Tty => "tty",
            Self::Pipes => "pipes",
            Self::Sync => "sync",
        }
    }
}

/// What the runtime passes to its exec helper.
#[derive(Debug, PartialEq, Eq)]
struct Args<'a> {
    dir: &'a str,
    cgroup: &'a str,
    pid: i32,
    start_time: u64,
    mode: Mode,
    command: &'a [String],
}

fn parse(args: &[String]) -> Option<Args<'_>> {
    let [dir, cgroup, pid, start_time, mode, command @ ..] = args else {
        return None;
    };
    let mode = match mode.as_str() {
        "tty" => Mode::Tty,
        "pipes" => Mode::Pipes,
        "sync" => Mode::Sync,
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
        mode,
        command,
    })
}

/// The arguments after `exec` for [`helper_main`].
pub(super) fn helper_args(
    dir: &str,
    cgroup: &str,
    pid: i32,
    start_time: u64,
    mode: Mode,
    command: &[String],
) -> Vec<String> {
    let mut args = vec![
        dir.to_owned(),
        cgroup.to_owned(),
        pid.to_string(),
        start_time.to_string(),
        mode.arg().to_owned(),
    ];
    args.extend(command.iter().cloned());
    args
}

/// Runs the exec helper and returns its exit code (see the module).
///
/// Must be called first thing in a fresh process, before any thread
/// starts: joining a mount namespace needs a single thread.
pub(super) fn helper_main(
    args: &[String],
    fresh: impl FnOnce() -> std::io::Result<FreshHelper>,
) -> i32 {
    let Some(args) = parse(args) else {
        eprintln!(
            "usage: runtime-init exec <dir> <cgroup> <pid> <start time> <tty|pipes|sync> <args>..."
        );
        return CANNOT_RUN;
    };
    match run(&args, fresh) {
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

fn run(
    args: &Args<'_>,
    fresh: impl FnOnce() -> std::io::Result<FreshHelper>,
) -> Result<i32, Failure> {
    let supervisor = (args.mode == Mode::Sync)
        .then(|| {
            let fresh = fresh().map_err(|e| cannot(format!("runtime-init: {e}")))?;
            let sockets = supervised::Registration::prepare(
                #[cfg(feature = "execsync-preregister-fixture")]
                args.command,
            )
            .map_err(|e| cannot(format!("ExecSync control: {e}")))?;
            Ok::<_, Failure>((fresh, sockets))
        })
        .transpose()?;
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
    let transition = config
        .process
        .apparmor
        .as_ref()
        .and_then(crate::apparmor::AppArmor::name)
        .map(|name| {
            super::apparmor::verify_current(args.pid.unsigned_abs(), name)?;
            super::apparmor::Transition::reserve(name)
        })
        .transpose()
        .map_err(cannot)?;
    fs::write(format!("{}/cgroup.procs", args.cgroup), "0")
        .map_err(|e| cannot(format!("join cgroup {}: {e}", args.cgroup)))?;
    nix::sched::setns(&pidfd, namespaces(&config))
        .map_err(|e| cannot(format!("join the container's namespaces: {e}")))?;
    if supervisor.is_some() {
        drop(pidfd);
    }
    // Now inside the container's root.
    rustix::process::chdir(config.process.cwd.as_str())
        .map_err(|e| cannot(format!("working directory {}: {e}", config.process.cwd)))?;
    if args.mode == Mode::Tty {
        rustix::process::setsid().map_err(|e| cannot(format!("setsid: {e}")))?;
        rustix::process::ioctl_tiocsctty(std::io::stdin().as_fd())
            .map_err(|e| cannot(format!("controlling terminal: {e}")))?;
    }
    let name = &args.command[0];
    let executable = resolve_executable(name, config.path_var(), is_executable)
        .ok_or_else(|| (NOT_FOUND, format!("executable not found: {name}")))?;

    // A terminal's ^C and ^\ are for the command; the helper outlives them
    // to report its exit. Unblocked only while the command starts.
    let mut terminal = SigSet::empty();
    if args.mode == Mode::Tty {
        terminal.add(NixSignal::SIGINT);
        terminal.add(NixSignal::SIGQUIT);
    }
    terminal
        .thread_block()
        .map_err(|e| cannot(format!("block signals: {e}")))?;
    if let Some(transition) = transition {
        transition.verify().map_err(cannot)?;
    }
    init::close_others_on_exec().map_err(cannot)?;
    init::lock_down(&config).map_err(cannot)?;

    let mut command = Command::new(&executable);
    command.arg0(name).args(&args.command[1..]).env_clear();
    for entry in &config.process.env {
        if let Some((key, value)) = entry.split_once('=') {
            command.env(key, value);
        }
    }
    if let Some((fresh, registration)) = supervisor {
        return supervised::run(fresh, registration, command)
            .map_err(|e| cannot(format!("supervise ExecSync command: {e}")));
    }
    terminal
        .thread_unblock()
        .map_err(|e| cannot(format!("unblock signals: {e}")))?;
    let spawned = command.spawn();
    let _ = terminal.thread_block();
    let mut child = spawned.map_err(|e| cannot(format!("start {executable}: {e}")))?;
    let status = child.wait().map_err(|e| cannot(format!("wait: {e}")))?;
    Ok(code(status))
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
        let args = helper_args("/run/c", "/sys/fs/cgroup/c", 42, 7, Mode::Tty, &command);
        assert_eq!(
            parse(&args),
            Some(Args {
                dir: "/run/c",
                cgroup: "/sys/fs/cgroup/c",
                pid: 42,
                start_time: 7,
                mode: Mode::Tty,
                command: &command,
            })
        );
    }

    #[test]
    fn bad_helper_args_are_refused() {
        let args = helper_args("/d", "/c", 1, 2, Mode::Pipes, &[]);
        assert_eq!(parse(&args), None, "no command");
        let mut args = helper_args("/d", "/c", 1, 2, Mode::Pipes, &["true".to_owned()]);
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
