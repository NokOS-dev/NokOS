use std::io::{BufRead, BufReader};
use std::os::fd::AsFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, getpgid, getpid, pidfd_open, pidfd_send_signal,
    set_child_subreaper, setsid, waitid,
};

use super::cancel_command;

const TEST: &str =
    "linux::exec::supervised::tests::cancel_preserves_only_the_verified_command_group";
const SUPERVISOR: &str = "NOK_TEST_EXECSYNC_GROUP_SUPERVISOR";

#[test]
fn cancel_preserves_only_the_verified_command_group() {
    if std::env::var_os(SUPERVISOR).is_some() {
        // Job control and adoption must stay isolated from other tests.
        setsid().unwrap();
        set_child_subreaper(Some(getpid())).unwrap();
        check_cancel(true);
        check_cancel(false);
    } else {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(SUPERVISOR, "1")
            .status()
            .unwrap();
        assert!(status.success());
    }
}

fn check_cancel(own_group: bool) {
    let mut shell = Command::new("/bin/sh");
    shell
        .args(["-c", "sleep 30 & printf '%s\n' \"$!\"; wait"])
        .stdout(Stdio::piped());
    if own_group {
        shell.process_group(0);
    }
    let mut command = shell.spawn().unwrap();
    let command_pid = pid(command.id());
    let command_fd = pidfd_open(command_pid, PidfdFlags::empty()).unwrap();
    let mut descendant = String::new();
    BufReader::new(command.stdout.take().unwrap())
        .read_line(&mut descendant)
        .unwrap();
    let descendant_pid = pid(descendant.trim().parse().unwrap());
    let descendant_fd = pidfd_open(descendant_pid, PidfdFlags::empty()).unwrap();

    let expected_group = if own_group { command_pid } else { getpid() };
    assert_eq!(getpgid(Some(command_pid)).unwrap(), expected_group);
    assert_eq!(getpgid(Some(descendant_pid)).unwrap(), expected_group);
    let result = cancel_command(command_pid, command_fd.as_fd());
    let command_ended = ready(&command_fd, 3);
    if !command_ended {
        let _ = pidfd_send_signal(&command_fd, Signal::KILL);
    }
    let status = command.wait().unwrap();

    let descendant_ended = ready(&descendant_fd, if own_group { 3 } else { 0 });
    if !descendant_ended {
        // On the fallback case it should still be running and is ours now.
        pidfd_send_signal(&descendant_fd, Signal::KILL).unwrap();
    }
    let exit = waitid(WaitId::PidFd(descendant_fd.as_fd()), WaitIdOptions::EXITED)
        .unwrap()
        .unwrap();

    result.unwrap();
    assert!(command_ended);
    assert_eq!(status.signal(), Some(9));
    assert_eq!(descendant_ended, own_group);
    assert_eq!(exit.terminating_signal(), Some(9));
}

fn pid(number: u32) -> Pid {
    Pid::from_raw(i32::try_from(number).unwrap()).unwrap()
}

fn ready(fd: &impl AsFd, seconds: i64) -> bool {
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: seconds,
        tv_nsec: 0,
    };
    poll(&mut fds, Some(&timeout)).unwrap() == 1
}
