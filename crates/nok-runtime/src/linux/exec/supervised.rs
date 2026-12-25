//! A gated command forked after joining all namespaces and applying OCI security.

#[cfg(feature = "execsync-preregister-fixture")]
mod pre_register_fixture;

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

use nix::unistd::ForkResult;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{Dir, Mode, OFlags, PROC_SUPER_MAGIC};
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, WaitOptions, getpgid, getpid, getsid,
    kill_process, kill_process_group, pidfd_open, pidfd_send_signal, setpgid, setsid, waitid,
    waitpid,
};

use crate::exec_sync::{self, Message};
use crate::linux::helper::FreshHelper;

pub(super) struct Registration {
    command: OwnedFd,
    null: File,
    fd_dir: Dir,
    #[cfg(feature = "execsync-preregister-fixture")]
    pause_before_register: bool,
}

impl Registration {
    /// Publish a receive endpoint before any command exists. The command can
    /// register through its own socket even if the helper dies after fork.
    pub(super) fn prepare(
        #[cfg(feature = "execsync-preregister-fixture")] command_args: &[String],
    ) -> io::Result<Self> {
        match exec_sync::receive(io::stdin(), false)? {
            Some(packet) if packet.message == Message::Begin => {}
            _ => return Err(io::ErrorKind::ConnectionAborted.into()),
        }
        // A private session binds even a late self-registration to this request.
        setsid()?;
        let null = File::open("/dev/null")?;
        let fd_dir = host_fd_dir()?;
        let (owner, command) = exec_sync::pair()?;
        exec_sync::send(io::stdin(), Message::Relay, &[owner.as_fd()])?;
        drop(owner);
        match exec_sync::receive(io::stdin(), false)? {
            Some(packet) if packet.message == Message::Launch => Ok(Self {
                command,
                null,
                fd_dir,
                #[cfg(feature = "execsync-preregister-fixture")]
                pause_before_register: pre_register_fixture::matches(command_args),
            }),
            _ => Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }
}

fn host_fd_dir() -> io::Result<Dir> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let dir = rustix::fs::open("/proc/self/fd", flags, Mode::empty())?;
    if rustix::fs::fstatfs(&dir)?.f_type != PROC_SUPER_MAGIC {
        return Err(io::Error::other(
            "ExecSync fd inventory requires host procfs",
        ));
    }
    Dir::new(dir).map_err(Into::into)
}

fn verify_fds(mut dir: Dir, allowed: &[RawFd]) -> io::Result<()> {
    let directory = dir.fd()?.as_raw_fd();
    for entry in &mut dir {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let fd = std::str::from_utf8(name)
            .ok()
            .and_then(|name| name.parse::<RawFd>().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        if fd != directory && !allowed.contains(&fd) {
            return Err(io::Error::other(format!(
                "unexpected descriptor {fd} before ExecSync fork"
            )));
        }
    }
    Ok(())
}

pub(super) fn run(
    fresh: FreshHelper,
    registration: Registration,
    mut command: Command,
) -> io::Result<i32> {
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};

    let Registration {
        command: socket,
        null,
        fd_dir,
        #[cfg(feature = "execsync-preregister-fixture")]
        pause_before_register,
    } = registration;
    // The listing was opened on host procfs before setns and is consumed
    // here, before any process with these descriptors enters the target PID
    // namespace. CLOEXEC alone would only protect the eventual exec.
    verify_fds(fd_dir, &[0, 1, 2, socket.as_raw_fd(), null.as_raw_fd()])?;
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    match fresh.fork()? {
        ForkResult::Child => {
            // Replace the helper's cancellation fd with the workload's stdin
            // before advertising our PID. No command runs before Release.
            rustix::stdio::dup2_stdin(&null)?;
            drop(null);
            // The helper is in a separate group in the same private session.
            setpgid(None, None)?;
            let pidfd = pidfd_open(getpid(), PidfdFlags::empty())?;
            #[cfg(feature = "execsync-preregister-fixture")]
            if pause_before_register {
                pre_register_fixture::wait()?;
            }
            exec_sync::send(&socket, Message::Register, &[pidfd.as_fd()])?;
            drop(pidfd);
            match exec_sync::receive(&socket, false)? {
                Some(packet) if packet.message == Message::Release => {
                    drop(socket);
                    Err(command.exec())
                }
                Some(_) => Err(io::ErrorKind::InvalidData.into()),
                None => Ok(super::CANNOT_RUN),
            }
        }
        ForkResult::Parent { child } => {
            drop(socket);
            drop(null);
            let pid = Pid::from_raw(child.as_raw()).ok_or(io::ErrorKind::InvalidData)?;
            let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
                Ok(fd) => fd,
                Err(error) => {
                    // No wait has consumed this fresh fork result. Keep the
                    // direct setup cleanup even if we cannot allocate a pidfd.
                    if owns_command(WaitId::Pid(pid)) && kill_process(pid, Signal::KILL).is_ok() {
                        let _ = wait_command_exit(pid);
                    }
                    return Err(error.into());
                }
            };
            match wait_command(pid, pidfd.as_fd()) {
                Ok(code) => Ok(code),
                Err(error) => {
                    // Failure cleanup may only signal the exact child.
                    if pidfd_send_signal(&pidfd, Signal::KILL).is_ok() {
                        let _ = wait_command_exit(pid);
                    }
                    Err(error)
                }
            }
        }
    }
}

fn wait_command(pid: Pid, pidfd: BorrowedFd<'_>) -> io::Result<i32> {
    let stdin = io::stdin();
    let mut fds = [
        PollFd::new(&pidfd, PollFlags::IN),
        PollFd::new(&stdin, PollFlags::IN | PollFlags::RDHUP),
    ];
    loop {
        match poll(&mut fds, None) {
            Err(rustix::io::Errno::INTR) => continue,
            result => {
                result?;
            }
        }
        if !fds[0].revents().is_empty() {
            break;
        }
        if !fds[1].revents().is_empty() {
            cancel_command(pid, pidfd)?;
            break;
        }
    }
    wait_command_exit(pid)
}

fn cancel_command(pid: Pid, pidfd: BorrowedFd<'_>) -> io::Result<()> {
    // A successful non-consuming wait proves this is still our child. Its
    // unreaped PID reserves the group number until we finish signalling, and
    // the private session excludes other requests from joining that group.
    if owns_command(WaitId::PidFd(pidfd))
        && getsid(Some(pid)) == Ok(getpid())
        && getpgid(Some(pid)) == Ok(pid)
    {
        let _ = kill_process_group(pid, Signal::KILL);
    }

    // Group membership can change after the check, and a successful group
    // signal need not reach every member. Always address the child directly.
    match pidfd_send_signal(pidfd, Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn owns_command(target: WaitId<'_>) -> bool {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(target.clone(), options) {
            Err(rustix::io::Errno::INTR) => {}
            result => return result.is_ok(),
        }
    }
}

fn wait_command_exit(pid: Pid) -> io::Result<i32> {
    loop {
        match waitpid(Some(pid), WaitOptions::empty()) {
            Ok(Some((_, status))) if status.exited() || status.signaled() => {
                return Ok(status
                    .exit_status()
                    .unwrap_or_else(|| 128 + status.terminating_signal().unwrap_or(0)));
            }
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
#[path = "supervised_tests.rs"]
mod tests;
