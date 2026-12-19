//! Starting service processes and reaping children.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use nix::sys::signal::SigSet;
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
use nok_common::init_proto::ENV_FD;
use rustix::io::FdFlags;
use rustix::process::{Pid, WaitOptions, wait, waitpid};

use crate::supervisor::{Exit, Spec};

/// Starts a service and returns its PID.
///
/// The child would inherit the signals nok-init blocks, and a blocked SIGTERM
/// never stops a service, so its signal mask is cleared.
///
/// `vault` is the service's end of the vault socket: it is made inheritable
/// and its number is put in [`ENV_FD`] (ADR-016). The caller closes its copy
/// right after; nok-init has one thread, so no other child can get it.
pub fn spawn(spec: &Spec, args: &[String], vault: Option<BorrowedFd<'_>>) -> io::Result<u32> {
    let mut command = Command::new(spec.path);
    command
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/usr/sbin");
    // After env_clear, which would drop it.
    if let Some(fd) = vault {
        rustix::io::fcntl_setfd(fd, FdFlags::empty())?;
        command.env(ENV_FD, fd.as_raw_fd().to_string());
    }
    // SAFETY: the closure runs between fork and exec. It only calls
    // pthread_sigmask, which is async-signal-safe, and does not allocate.
    // Unblocking in nok-init around the spawn instead could lose a signal.
    unsafe {
        command.pre_exec(|| Ok(SigSet::empty().thread_set_mask()?));
    }
    let child = command.stdin(Stdio::null()).spawn()?;
    // Dropping `Child` does not wait for it; `reap` does.
    Ok(child.id())
}

/// An ended child, with its start time if `/proc` still showed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reaped {
    pub pid: u32,
    pub exit: Exit,
    /// Field 22 of `/proc/<pid>/stat`; with the PID it names the process
    /// (ADR-016).
    pub start_time: Option<u64>,
}

/// Reaps one ended child, including orphans whose parent was PID 1's
/// descendant. Returns `None` when there is nothing left to reap.
pub fn reap() -> Option<(u32, Exit)> {
    reap_one().map(|r| (r.pid, r.exit))
}

/// Like [`reap`], and reads the start time first: the child is looked at
/// with `WNOWAIT`, so `/proc/<pid>` is still there, and then reaped by PID.
/// If the look fails (nix knows only the standard signals), the child is
/// reaped as before, without a start time: a zombie must never stay.
pub fn reap_one() -> Option<Reaped> {
    loop {
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
        let peeked = match waitid(Id::All, flags) {
            Ok(WaitStatus::Exited(pid, _) | WaitStatus::Signaled(pid, _, _)) => Some(pid),
            Ok(_) => return None,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(nix::errno::Errno::ECHILD) => return None,
            Err(_) => None,
        };
        let start_time = peeked
            .and_then(|pid| u32::try_from(pid.as_raw()).ok())
            .and_then(nok_common::proc_stat::read_start_time);
        let target = peeked.and_then(|pid| Pid::from_raw(pid.as_raw()));
        let result = match target {
            Some(pid) => waitpid(Some(pid), WaitOptions::NOHANG),
            None => wait(WaitOptions::NOHANG),
        };
        match result {
            Ok(Some((pid, status))) => {
                let pid = pid.as_raw_nonzero().get().unsigned_abs();
                let exit = if let Some(code) = status.exit_status() {
                    Exit::Code(code)
                } else if let Some(signal) = status.terminating_signal() {
                    Exit::Signal(signal)
                } else {
                    // Not an exit; look for the next child.
                    continue;
                };
                return Some(Reaped {
                    pid,
                    exit,
                    start_time,
                });
            }
            Err(rustix::io::Errno::INTR) => {}
            // Nothing has ended, or there are no children.
            Ok(None) | Err(_) => return None,
        }
    }
}
