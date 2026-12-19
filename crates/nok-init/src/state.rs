//! `/var` before any service starts (docs/plan.md §5.2 step 3, ADR-014).
//!
//! The `nok-state` program prepares the STATE partition and mounts it. If it
//! fails, takes too long or finds no partition, `/var` lives in memory and the
//! machine keeps booting.

use crate::supervisor::Exit;

/// Exit codes of `nok-state`; the same as `nok_state::exit`.
const MOUNTED: i32 = 0;
const NOT_FOUND: i32 = 3;
const REBOOT: i32 = 10;

/// What to do after `nok-state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// `/var` is on the STATE partition.
    Disk,
    /// The partition table changed; the kernel reads it on the next boot.
    Reboot,
    /// `/var` goes in memory, for this reason.
    Memory(String),
}

/// `result` is how `nok-state` ended, or why it did not.
pub fn verdict(result: Result<Exit, String>) -> Verdict {
    match result {
        Ok(Exit::Code(MOUNTED)) => Verdict::Disk,
        Ok(Exit::Code(REBOOT)) => Verdict::Reboot,
        Ok(Exit::Code(NOT_FOUND)) => Verdict::Memory("no STATE partition".to_owned()),
        Ok(Exit::Code(code)) => Verdict::Memory(format!("nok-state failed with exit code {code}")),
        Ok(Exit::Signal(signal)) => {
            Verdict::Memory(format!("nok-state was killed by signal {signal}"))
        }
        Err(reason) => Verdict::Memory(reason),
    }
}

#[cfg(target_os = "linux")]
pub use linux::prepare;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use rustix::mount::{MountFlags, UnmountFlags, mount, unmount};

    use super::{Verdict, verdict};
    use crate::events::Waiter;
    use crate::log::Logger;
    use crate::process;
    use crate::shutdown::{Action, parse_mountinfo};
    use crate::supervisor::{Exit, Spec};

    const PROGRAM: Spec = Spec {
        name: "nok-state",
        path: "/usr/bin/nok-state",
        vault: false,
        args: None,
    };
    /// Formatting, checking and growing a large disk takes a while.
    const LIMIT: Duration = Duration::from_secs(300);
    /// After SIGKILL.
    const KILL_WAIT: Duration = Duration::from_secs(5);
    const VAR: &str = "/var";
    /// Present while `/var` is in memory; holds the reason.
    const IN_MEMORY: &str = "/run/nok/var-in-memory";
    /// Made on the disk and in memory alike.
    const DIRS: &[(&str, u32)] = &[("/var/lib/nok", 0o700), ("/var/log", 0o755)];

    /// Runs `nok-state` and makes `/var` ready, unless the machine has to
    /// reboot. Also returns a shutdown request that came meanwhile.
    pub fn prepare(waiter: &mut Waiter, log: &mut Logger) -> (Verdict, Option<Action>) {
        let mut request = None;
        let result = match process::spawn(&PROGRAM, &[], None) {
            Ok(pid) => {
                log.info(&format!("nok-state started as pid {pid}"));
                wait_for(pid, waiter, &mut request, log)
            }
            Err(e) => Err(format!("cannot start nok-state: {e}")),
        };
        let verdict = verdict(result);
        match &verdict {
            Verdict::Disk => log.info("/var is on the STATE partition"),
            Verdict::Reboot => log.info("rebooting to use the grown STATE partition"),
            Verdict::Memory(reason) => {
                log.warning(&format!("/var is in memory: {reason}"));
                in_memory(reason, log);
            }
        }
        if verdict != Verdict::Reboot {
            for (dir, mode) in DIRS {
                let made = fs::create_dir_all(dir)
                    .and_then(|()| fs::set_permissions(dir, fs::Permissions::from_mode(*mode)));
                if let Err(e) = made {
                    log.error(&format!("cannot make {dir}: {e}"));
                }
            }
        }
        (verdict, request)
    }

    fn wait_for(
        pid: u32,
        waiter: &mut Waiter,
        request: &mut Option<Action>,
        log: &mut Logger,
    ) -> Result<Exit, String> {
        let deadline = Instant::now() + LIMIT;
        loop {
            while let Some((ended, exit)) = process::reap() {
                if ended == pid {
                    return Ok(exit);
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            // Errors make it sleep instead; the deadline still holds.
            let (asked, _) = waiter.wait(Some(left));
            *request = request.or(asked);
        }
        log.error("nok-state did not finish in time, killing it");
        if let Ok(raw) = i32::try_from(pid)
            && let Err(e) = kill(Pid::from_raw(raw), Signal::SIGKILL)
        {
            log.error(&format!("cannot kill nok-state: {e}"));
        }
        let deadline = Instant::now() + KILL_WAIT;
        while Instant::now() < deadline {
            if process::reap().is_some_and(|(ended, _)| ended == pid) {
                break;
            }
            let _ = waiter.wait(Some(Duration::from_millis(100)));
        }
        Err(format!("nok-state did not finish in {} s", LIMIT.as_secs()))
    }

    /// Mounts a tmpfs on `/var` and leaves a note in `/run/nok`.
    fn in_memory(reason: &str, log: &mut Logger) {
        let mounted = fs::read("/proc/self/mountinfo")
            .map(|info| parse_mountinfo(&info).iter().any(|p| p == Path::new(VAR)))
            .unwrap_or(false);
        // Left by a nok-state that failed or was killed after mounting.
        if mounted && let Err(e) = unmount(VAR, UnmountFlags::DETACH) {
            log.error(&format!("cannot unmount {VAR}: {e}"));
        }
        let _ = fs::create_dir(VAR);
        let flags = MountFlags::NODEV | MountFlags::NOSUID | MountFlags::NOATIME;
        if let Err(e) = mount("tmpfs", VAR, "tmpfs", flags, Some(c"mode=0755")) {
            log.error(&format!("cannot mount tmpfs on {VAR}: {e}"));
        }
        let note = fs::create_dir_all("/run/nok")
            .and_then(|()| fs::write(IN_MEMORY, format!("{reason}\n")));
        if let Err(e) = note {
            log.error(&format!("cannot write {IN_MEMORY}: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_match_nok_state() {
        assert_eq!(verdict(Ok(Exit::Code(0))), Verdict::Disk);
        assert_eq!(verdict(Ok(Exit::Code(10))), Verdict::Reboot);
        assert_eq!(
            verdict(Ok(Exit::Code(3))),
            Verdict::Memory("no STATE partition".to_owned())
        );
    }

    #[test]
    fn failures_keep_the_reason() {
        assert_eq!(
            verdict(Ok(Exit::Code(1))),
            Verdict::Memory("nok-state failed with exit code 1".to_owned())
        );
        assert_eq!(
            verdict(Ok(Exit::Signal(9))),
            Verdict::Memory("nok-state was killed by signal 9".to_owned())
        );
        assert_eq!(
            verdict(Err("cannot start nok-state: x".to_owned())),
            Verdict::Memory("cannot start nok-state: x".to_owned())
        );
    }
}
