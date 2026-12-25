//! A just-started PID namespace init can ignore TERM until it catches or blocks
//! the signal. A thread-local mask only describes the whole target when it has
//! a single thread.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use nok_common::proc_stat;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, open, openat};
use rustix::process::{Signal, pidfd_send_signal};

use super::{Entry, LocalPidInit};

const START_WINDOW: Duration = Duration::from_millis(50);
const PROBE_INTERVAL: Duration = Duration::from_millis(2);
const TERM_BIT: u64 = 1 << (Signal::TERM.as_raw() - 1);

pub(super) struct RecentTerm {
    pid: u32,
    start_time: u64,
    pidfd: OwnedFd,
    until: Instant,
}

impl RecentTerm {
    pub(super) fn capture(entry: &Entry, signal: Signal) -> Option<Self> {
        if signal != Signal::TERM {
            return None;
        }
        let Some(LocalPidInit::Started(started)) = entry.local_pid_init else {
            return None;
        };
        let until = started + START_WINDOW;
        if Instant::now() >= until {
            return None;
        }
        let container = &entry.container;
        Some(Self {
            pid: container.pid().as_raw_nonzero().get().unsigned_abs(),
            start_time: container.start_time(),
            pidfd: container.pidfd()?.try_clone_to_owned().ok()?,
            until,
        })
    }

    pub(super) fn send(&self, id: &str) -> rustix::io::Result<()> {
        self.wait(id);
        // Send only through the original pidfd, even when the probe could
        // not confirm readiness or the table changed during the wait.
        match pidfd_send_signal(&self.pidfd, Signal::TERM) {
            Err(rustix::io::Errno::SRCH) => Ok(()),
            result => result,
        }
    }

    fn wait(&self, id: &str) {
        // Hold the proc directory open so its files cannot switch to a
        // different process if the numeric PID is reused during the probe.
        let Ok(proc) = open(
            format!("/proc/{}", self.pid),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        ) else {
            return;
        };
        if read_proc(&proc, "stat")
            .ok()
            .and_then(|stat| proc_stat::start_time(&stat))
            != Some(self.start_time)
        {
            return;
        }
        let mut reported_wait = false;
        let mut exited = [PollFd::new(&self.pidfd, PollFlags::IN)];
        while Instant::now() < self.until {
            let Ok(status) = read_proc(&proc, "status") else {
                return;
            };
            if term_ready(&status, self.pid) != Some(false) {
                return;
            }
            let left = self.until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let Ok(delay) = Timespec::try_from(PROBE_INTERVAL.min(left)) else {
                return;
            };
            if !reported_wait {
                tracing::debug!(
                    %id,
                    host_pid = self.pid,
                    remaining_us = left.as_micros(),
                    "early SIGTERM waiting for PID 1 readiness"
                );
                reported_wait = true;
            }
            // A readable pidfd (including an already-exited task) or an
            // observation error ends the hint and hands control back to Stop.
            if !matches!(poll(&mut exited, Some(&delay)), Ok(0)) {
                return;
            }
        }
    }
}

fn read_proc(dir: impl AsFd, name: &str) -> io::Result<Vec<u8>> {
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let mut bytes = Vec::new();
    File::from(fd).take(16 * 1024).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `None` means the prerequisite could not be verified. Stop then uses
/// the ordinary signal path.
fn term_ready(status: &[u8], host_pid: u32) -> Option<bool> {
    let status = std::str::from_utf8(status).ok()?;
    let field = |key| status.lines().find_map(|line| line.strip_prefix(key));
    let mut pids = field("NSpid:")?.split_ascii_whitespace();
    if pids.next()?.parse::<u32>().ok()? != host_pid || pids.last()? != "1" {
        return None;
    }
    let mask = |key| u64::from_str_radix(field(key)?.trim(), 16).ok();
    if mask("SigCgt:")? & TERM_BIT != 0 {
        return Some(true);
    }
    match field("Threads:")?.trim().parse::<u32>().ok()? {
        0 => None,
        1 => Some(mask("SigBlk:")? & TERM_BIT != 0),
        _ => Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(pids: &str, threads: &str, caught: &str, blocked: &str) -> Vec<u8> {
        format!("NSpid:\t{pids}\nThreads:\t{threads}\nSigCgt:\t{caught}\nSigBlk:\t{blocked}\n")
            .into_bytes()
    }

    #[test]
    fn process_wide_term_handler_is_ready_for_any_thread_count() {
        assert_eq!(
            term_ready(&status("60 1", "1", "4440", "0"), 60),
            Some(true)
        );
        assert_eq!(
            term_ready(&status("60 1", "4", "4440", "0"), 60),
            Some(true)
        );
    }

    #[test]
    fn blocked_term_is_ready_only_with_one_thread() {
        assert_eq!(
            term_ready(&status("60 1", "1", "0440", "0"), 60),
            Some(false)
        );
        assert_eq!(
            term_ready(&status("60 7 1", "1", "0", "4000"), 60),
            Some(true)
        );
        assert_eq!(
            term_ready(&status("60 7 1", "2", "0", "4000"), 60),
            Some(false)
        );
    }

    #[test]
    fn unverified_or_non_init_targets_do_not_wait() {
        for pids in ["60", "60 2", "61 1", "1"] {
            assert_eq!(term_ready(&status(pids, "1", "0", "0"), 60), None);
        }
    }

    #[test]
    fn malformed_or_missing_mask_and_thread_fields_cannot_make_blocked_term_ready() {
        for threads in ["0", "?", "1 extra", ""] {
            assert_eq!(term_ready(&status("60 1", threads, "0", "4000"), 60), None);
        }
        assert_eq!(term_ready(&status("60 1", "1", "?", "4000"), 60), None);
        assert_eq!(term_ready(&status("60 1", "1", "0", "?"), 60), None);
        assert_eq!(
            term_ready(b"NSpid: 60 1\nSigCgt: 0\nSigBlk: 4000\n", 60),
            None
        );
    }
}
