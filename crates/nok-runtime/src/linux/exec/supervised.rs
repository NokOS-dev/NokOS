//! A gated command forked after joining all namespaces and applying OCI security.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

use nix::unistd::ForkResult;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitOptions, getpid, kill_process, pidfd_open, pidfd_send_signal,
    setsid, waitpid,
};

use crate::exec_sync::{self, Message};
use crate::linux::helper::FreshHelper;

pub(super) struct Registration {
    command: OwnedFd,
    null: File,
}

impl Registration {
    /// Publish a receive endpoint before any command exists. The command can
    /// register through its own socket even if the helper dies after fork.
    pub(super) fn prepare() -> io::Result<Self> {
        match exec_sync::receive(io::stdin(), false)? {
            Some(packet) if packet.message == Message::Begin => {}
            _ => return Err(io::ErrorKind::ConnectionAborted.into()),
        }
        // A private session binds even a late self-registration to this request.
        setsid()?;
        let null = File::open("/dev/null")?;
        let (owner, command) = exec_sync::pair()?;
        exec_sync::send(io::stdin(), Message::Relay, &[owner.as_fd()])?;
        drop(owner);
        match exec_sync::receive(io::stdin(), false)? {
            Some(packet) if packet.message == Message::Launch => Ok(Self { command, null }),
            _ => Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }
}

pub(super) fn run(
    fresh: FreshHelper,
    registration: Registration,
    mut command: Command,
) -> io::Result<i32> {
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};

    // The gated child inherits the container's mounts and OCI restrictions. It
    // holds no container namespace fd or host procfs handle across this fork.
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    let Registration {
        command: socket,
        null,
    } = registration;
    match fresh.fork()? {
        ForkResult::Child => {
            // Replace the helper's cancellation fd with the workload's stdin
            // before advertising our PID. No command runs before Release.
            rustix::stdio::dup2_stdin(&null)?;
            drop(null);
            let pidfd = pidfd_open(getpid(), PidfdFlags::empty())?;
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
            match wait_command(pid) {
                Ok(code) => Ok(code),
                Err(error) => {
                    // Until wait succeeds this exact PID is our direct child.
                    // A setup failure must not leave the child at the gate.
                    if kill_process(pid, Signal::KILL).is_ok() {
                        let _ = wait_command_exit(pid);
                    }
                    Err(error)
                }
            }
        }
    }
}

fn wait_command(pid: Pid) -> io::Result<i32> {
    let pidfd = pidfd_open(pid, PidfdFlags::empty())?;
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
            match pidfd_send_signal(&pidfd, Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    wait_command_exit(pid)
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
