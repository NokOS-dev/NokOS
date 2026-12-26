//! Reclaim a registered ExecSync command only after actual reparenting.

use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nok_common::proc_stat::read_start_time;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, getpid, getsid, pidfd_send_signal, waitid,
};

#[derive(Debug)]
pub(super) struct CommandChild {
    fd: OwnedFd,
    pid: Pid,
    start: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReapedStatus {
    Code(i32),
    Signal(i32),
}

impl ReapedStatus {
    pub(super) fn exit_code(&self) -> i32 {
        match *self {
            Self::Code(code) => code,
            Self::Signal(signal) => 128 + signal,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ReapedCommand {
    pub(super) status: ReapedStatus,
    /// The child had no exit status when recovery attempted to kill it.
    pub(super) forced: bool,
}

fn invalid() -> io::Error {
    io::Error::other("ExecSync child identity could not be verified")
}

fn host_pid(fd: BorrowedFd<'_>) -> io::Result<Option<Pid>> {
    // All observations are made by nokd on its host procfs.
    let contents = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
    let number = contents
        .lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|value| value.trim().parse::<i32>().ok())
        .ok_or_else(invalid)?;
    if number == -1 {
        Ok(None)
    } else {
        if number <= 0 {
            return Err(invalid());
        }
        Pid::from_raw(number).map(Some).ok_or_else(invalid)
    }
}

fn identity(pid: Pid) -> io::Result<(u64, Pid)> {
    let raw = pid.as_raw_nonzero().get().unsigned_abs();
    let start = read_start_time(raw).ok_or_else(invalid)?;
    let contents = fs::read_to_string(format!("/proc/{raw}/status"))?;
    let parent = contents
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .and_then(|value| value.trim().parse::<i32>().ok())
        .and_then(Pid::from_raw)
        .ok_or_else(invalid)?;
    Ok((start, parent))
}

impl CommandChild {
    /// The helper PID is still reserved by its unconsumed Child. Only a
    /// process in its private session may register, even after reparenting.
    pub(super) fn register(fd: OwnedFd, helper: Pid) -> io::Result<Option<Self>> {
        let Some(pid) = host_pid(fd.as_fd())? else {
            return Ok(None);
        };
        let verified = identity(pid).and_then(|(start, parent)| {
            if getsid(Some(pid))? != helper || (parent != helper && parent != getpid()) {
                return Err(invalid());
            }
            Ok(start)
        });
        match host_pid(fd.as_fd())? {
            None => Ok(None),
            Some(current) if current == pid => Ok(Some(Self {
                fd,
                pid,
                start: verified?,
            })),
            Some(_) => Err(invalid()),
        }
    }

    pub(super) fn parent(&self) -> io::Result<Option<Pid>> {
        let Some(current) = host_pid(self.fd.as_fd())? else {
            return Ok(None);
        };
        if current != self.pid {
            return Err(invalid());
        }
        let observed = identity(self.pid);
        match host_pid(self.fd.as_fd())? {
            None => Ok(None),
            Some(current) if current == self.pid => {
                let (start, parent) = observed?;
                if start != self.start {
                    return Err(invalid());
                }
                Ok(Some(parent))
            }
            Some(_) => Err(invalid()),
        }
    }

    /// May only be called after the exact helper is known to have exited.
    pub(super) async fn reclaim(self) -> io::Result<Option<ReapedCommand>> {
        let Some(parent) = self.parent()? else {
            // The pidfd no longer names a process. This wait did not
            // observe who reaped it or how the command ended.
            return Ok(None);
        };
        if parent != getpid() {
            return Err(io::Error::other(
                "ExecSync command did not become a child of nokd",
            ));
        }
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG;
        // ECHILD here is an error. A pidfd by itself confers no wait ownership.
        let fd = self.fd;
        let forced = wait_exit(fd.as_fd(), options | WaitIdOptions::NOWAIT)?.is_none();
        let status = if forced {
            match pidfd_send_signal(&fd, Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(error) => return Err(error.into()),
            }
            // Only a live adopted child needs a blocking wait. The RPC has
            // its own deadline and the request still holds its owner slot.
            tokio::task::spawn_blocking(move || consume(fd.as_fd(), WaitIdOptions::EXITED))
                .await
                .map_err(io::Error::other)??
        } else {
            consume(fd.as_fd(), options)?
        };
        Ok(Some(ReapedCommand { status, forced }))
    }
}

fn wait_exit(
    fd: BorrowedFd<'_>,
    options: WaitIdOptions,
) -> io::Result<Option<rustix::process::WaitIdStatus>> {
    loop {
        match waitid(WaitId::PidFd(fd), options) {
            Err(rustix::io::Errno::INTR) => {}
            result => return result.map_err(Into::into),
        }
    }
}

fn consume(fd: BorrowedFd<'_>, options: WaitIdOptions) -> io::Result<ReapedStatus> {
    let status = wait_exit(fd, options)?
        .ok_or_else(|| io::Error::other("ExecSync adopted child has no exit state"))?;
    if let Some(code) = status.exit_status() {
        Ok(ReapedStatus::Code(code))
    } else if let Some(signal) = status.terminating_signal() {
        Ok(ReapedStatus::Signal(signal))
    } else {
        Err(io::Error::other("unexpected ExecSync child wait status"))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::process::{PidfdFlags, pidfd_open, set_child_subreaper, setsid};

    use super::*;

    const ROLE: &str = "NOK_TEST_EXEC_SYNC_CHILD_ROLE";
    const TEST: &str = "streaming::exec_sync::child::tests::late_registration_requires_the_reserved_session_and_real_parent";

    #[test]
    fn late_registration_requires_the_reserved_session_and_real_parent() {
        match std::env::var(ROLE).as_deref() {
            Ok("helper") => {
                setsid().unwrap();
                let mut command = Command::new("/bin/sleep").arg("10").spawn().unwrap();
                println!("exec-test-command-pid={}", command.id());
                command.wait().unwrap();
            }
            Ok("supervisor") => check_adoption(),
            _ => {
                let status = test_process("supervisor").status().unwrap();
                assert!(status.success());
            }
        }
    }

    fn test_process(role: &str) -> Command {
        let mut process = Command::new(std::env::current_exe().unwrap());
        process
            .args(["--exact", TEST, "--nocapture"])
            .env(ROLE, role);
        process
    }

    fn pid(raw: u32) -> Pid {
        Pid::from_raw(i32::try_from(raw).unwrap()).unwrap()
    }

    fn check_adoption() {
        // Set the subreaper only in this isolated subprocess.
        set_child_subreaper(Some(getpid())).unwrap();
        let mut helper = test_process("helper")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let helper_pid = pid(helper.id());
        let mut output = BufReader::new(helper.stdout.take().unwrap());
        let raw: u32 = (&mut output)
            .lines()
            .map(|line| line.unwrap())
            .find_map(|line| line.split_once("exec-test-command-pid=")?.1.parse().ok())
            .expect("helper reports the direct child");
        let command_pid = pid(raw);
        let command_fd = pidfd_open(command_pid, PidfdFlags::empty()).unwrap();
        let helper_fd = pidfd_open(helper_pid, PidfdFlags::empty()).unwrap();
        assert_eq!(identity(command_pid).unwrap().1, helper_pid);
        assert!(
            CommandChild::register(command_fd.try_clone().unwrap(), getpid()).is_err(),
            "an unrelated session must not be accepted"
        );

        helper.kill().unwrap();
        let mut fds = [PollFd::new(&helper_fd, PollFlags::IN)];
        let deadline = Timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        assert_eq!(poll(&mut fds, Some(&deadline)).unwrap(), 1);
        // The request did not yet know the child before the helper died.
        // The unconsumed helper still reserves the private session number.
        let adopted = CommandChild::register(command_fd.try_clone().unwrap(), helper_pid)
            .unwrap()
            .unwrap();
        assert_eq!(adopted.parent().unwrap(), Some(getpid()));
        helper.wait().unwrap();

        let reaped = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), adopted.reclaim())
                    .await
                    .unwrap()
                    .unwrap()
            });
        assert_eq!(
            reaped,
            Some(ReapedCommand {
                status: ReapedStatus::Signal(9),
                forced: true
            }),
        );
        assert_eq!(host_pid(command_fd.as_fd()).unwrap(), None);
        assert_eq!(
            waitid(
                WaitId::PidFd(command_fd.as_fd()),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG
            )
            .unwrap_err(),
            rustix::io::Errno::CHILD
        );
    }
}
