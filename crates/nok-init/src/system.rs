//! System calls used by the shutdown sequence.

use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal as NixSignal, kill};
use nix::unistd::{ForkResult, Pid, fork};
use rustix::io::Errno;
use rustix::mount::{MountFlags, UnmountFlags, mount_remount, unmount};
use rustix::process::{WaitId, WaitIdOptions, waitid};
use rustix::system::{RebootCommand, reboot};

use crate::events::Waiter;
use crate::process;
use crate::shutdown::{Action, Signal, Step, System, Target, parse_mountinfo};
use crate::supervisor::Exit;

#[derive(Debug)]
pub struct Machine<'a> {
    pub waiter: &'a mut Waiter,
}

impl System for Machine<'_> {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wait(&mut self, timeout: Duration) {
        // Errors were logged by the main loop; the waiter then sleeps instead.
        let _ = self.waiter.wait(Some(timeout));
    }

    fn reap(&mut self) -> Option<(u32, Exit)> {
        process::reap()
    }

    fn any_left(&self) -> bool {
        // NOWAIT leaves an ended child for `reap`.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        !matches!(waitid(WaitId::All, options), Err(Errno::CHILD))
    }

    fn signal(&mut self, target: Target, signal: Signal) -> io::Result<()> {
        let pid = match target {
            Target::Pid(pid) => i32::try_from(pid).map_err(|_| io::ErrorKind::InvalidInput)?,
            Target::All => -1,
        };
        let signal = match signal {
            Signal::Term => NixSignal::SIGTERM,
            Signal::Kill => NixSignal::SIGKILL,
        };
        Ok(kill(Pid::from_raw(pid), signal)?)
    }

    fn mounts(&self) -> io::Result<Vec<PathBuf>> {
        Ok(parse_mountinfo(&std::fs::read("/proc/self/mountinfo")?))
    }

    /// Forks so that a hanging system call does not hang PID 1. Starting a
    /// program instead would read it from a disk that may be the problem. The
    /// power off call also ends its caller when the machine cannot power off,
    /// which must not be PID 1.
    fn start(&mut self, step: &Step) -> io::Result<u32> {
        // SAFETY: nok-init has one thread, so no lock can be held by another
        // thread at the time of the fork and the child may run any code.
        match unsafe { fork() }? {
            ForkResult::Parent { child } => Ok(child.as_raw().unsigned_abs()),
            ForkResult::Child => std::process::exit(match perform(step) {
                Ok(()) => 0,
                Err(e) => e.raw_os_error(),
            }),
        }
    }
}

fn perform(step: &Step) -> Result<(), Errno> {
    match step {
        Step::Sync => {
            rustix::fs::sync();
            Ok(())
        }
        Step::Unmount(path) => unmount(path, UnmountFlags::NOFOLLOW),
        Step::RootReadOnly => mount_remount("/", MountFlags::RDONLY, c""),
        Step::Finish(Action::Reboot) => reboot(RebootCommand::Restart),
        Step::Finish(Action::PowerOff) => reboot(RebootCommand::PowerOff),
    }
}

/// Makes Ctrl-Alt-Del send SIGINT to PID 1 instead of rebooting at once,
/// which would skip the shutdown sequence.
pub fn disable_instant_reboot() -> io::Result<()> {
    Ok(reboot(RebootCommand::CadOff)?)
}
