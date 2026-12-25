//! Read-only evidence for the critest ExecSync timeout reproduction.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::OnceLock;

use nok_common::proc_stat::read_start_time;
use rustix::process::{Pid, PidfdFlags, WaitId, WaitIdOptions, getpgid, pidfd_open, waitid};

const MAX_FILE: u64 = 8192;
const MAX_MEMBERS: usize = 16;

pub(crate) fn enabled() -> bool {
    static CRITEST_VM: OnceLock<bool> = OnceLock::new();
    tracing::enabled!(target: "cri_exec_timeout", tracing::Level::DEBUG)
        && *CRITEST_VM.get_or_init(|| {
            let opt_in = std::env::var_os("NOK_CRITEST_EXEC_TIMEOUT_TRACE");
            fs::read_to_string("/proc/cmdline")
                .is_ok_and(|cmdline| guest_opted_in(opt_in.as_deref(), &cmdline))
        })
}

fn guest_opted_in(opt_in: Option<&OsStr>, cmdline: &str) -> bool {
    opt_in == Some(OsStr::new("1"))
        && cmdline
            .split_ascii_whitespace()
            .any(|arg| arg == "nok.test=critest")
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_FILE)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| (key == name).then(|| value.trim()))
}

pub(crate) fn process(pid: u32) -> Option<String> {
    let start = read_start_time(pid)?;
    let path = format!("/proc/{pid}");
    let status = read(format!("{path}/status"))?;
    let namespace = fs::metadata(format!("{path}/ns/pid")).ok().map(|m| m.ino());
    let wchan = read(format!("{path}/wchan"));
    if read_start_time(pid) != Some(start) {
        return None;
    }
    let fields: Vec<_> = ["Name", "State", "PPid", "NSpid", "NSpgid"]
        .into_iter()
        .filter_map(|key| field(&status, key).map(|value| format!("{key}={value}")))
        .collect();
    Some(format!(
        "pid={pid} start_ticks={start} pidns={namespace:?} wchan={:?} {}",
        wchan.as_deref().map(str::trim),
        fields.join(" ")
    ))
}

fn cgroup_members(helper: u32) -> Option<Vec<u32>> {
    let cgroups = read(format!("/proc/{helper}/cgroup"))?;
    let path = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
    let relative = Path::new(path).strip_prefix("/").ok()?;
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let procs = Path::new("/sys/fs/cgroup")
        .join(relative)
        .join("cgroup.procs");
    let members: Vec<_> = read(procs)?
        .split_ascii_whitespace()
        .take(MAX_MEMBERS)
        .filter_map(|pid| pid.parse::<u32>().ok())
        .collect();
    members.contains(&helper).then_some(members)
}

struct Member {
    pid: u32,
    start: u64,
    command: Option<OwnedFd>,
}

impl Member {
    fn capture(pid: u32, helper: u32) -> Option<Self> {
        let start = read_start_time(pid)?;
        let status = read(format!("/proc/{pid}/status"))?;
        let parent = field(&status, "PPid").and_then(|v| v.parse::<u32>().ok());
        let command = (|| {
            if parent != Some(helper) {
                return None;
            }
            let pid = Pid::from_raw(i32::try_from(pid).ok()?)?;
            let group = Pid::from_raw(i32::try_from(helper).ok()?)?;
            if getpgid(Some(pid)).ok()? != group {
                return None;
            }
            pidfd_open(pid, PidfdFlags::empty()).ok()
        })();
        (read_start_time(pid) == Some(start)).then_some(Self {
            pid,
            start,
            command,
        })
    }
}

pub(crate) struct ExecTimeout {
    helper: u32,
    members: Vec<Member>,
}

impl ExecTimeout {
    pub(crate) fn capture(helper: u32) -> Self {
        let members = cgroup_members(helper)
            .unwrap_or_else(|| vec![helper])
            .into_iter()
            .filter_map(|pid| Member::capture(pid, helper))
            .collect();
        Self { helper, members }
    }

    pub(crate) fn snapshot(&self, stage: &str) {
        let helper = self.helper;
        tracing::debug!(target: "cri_exec_timeout", stage, helper, tracked = self.members.len(), "timeout snapshot");
        for member in &self.members {
            let pid = member.pid;
            let start_ticks = member.start;
            let observation = (read_start_time(pid) == Some(start_ticks))
                .then(|| process(pid))
                .flatten()
                .filter(|_| read_start_time(pid) == Some(start_ticks));
            // WNOWAIT observes a waitable exit without taking it from its owner.
            let wait = member.command.as_ref().map(|fd| {
                waitid(
                    WaitId::PidFd(fd.as_fd()),
                    WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
                )
                .map(|status| status.map(|s| (s.exit_status(), s.terminating_signal())))
            });
            tracing::debug!(target: "cri_exec_timeout", stage, helper, pid, start_ticks, ?observation, ?wait, "timeout member");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_probe_requires_the_critest_boot_and_opt_in() {
        let enabled = Some(OsStr::new("1"));
        assert!(guest_opted_in(enabled, "quiet nok.test=critest\n"));
        assert!(!guest_opted_in(None, "nok.test=critest"));
        assert!(!guest_opted_in(Some(OsStr::new("0")), "nok.test=critest"));
        for cmdline in ["quiet", "nok.test=cri-stats", "nok.test=critest-other"] {
            assert!(!guest_opted_in(enabled, cmdline));
        }
    }
}
