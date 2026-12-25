//! Read-only evidence for the critest ExecSync timeout reproduction.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::process::ExitStatus;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use nok_common::proc_stat::read_start_time;
use rustix::process::{Pid, PidfdFlags, WaitId, WaitIdOptions, getpgid, pidfd_open, waitid};
use tokio::time::Instant;

use crate::streaming::exec::TerminationAttempt;

const MAX_FILE: u64 = 8192;
const MAX_MEMBERS: usize = 16;
pub(crate) const QUIET_WINDOW: Duration = Duration::from_millis(100);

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

pub(crate) fn sampled_unix_us() -> Option<u128> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|time| time.as_micros())
}

// Wait on the async timer, then keep console writes off the async workers.
pub(crate) fn report_after(deadline: Instant, report: impl FnOnce() + Send + 'static) {
    let span = tracing::Span::current();
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        drop(tokio::task::spawn_blocking(move || span.in_scope(report)));
    });
}

fn fields(status: &str) -> String {
    ["Name", "State", "PPid", "NSpid", "NSpgid"]
        .into_iter()
        .filter_map(|key| field(status, key).map(|value| format!("{key}={value}")))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) struct ProcessSample {
    pid: u32,
    start_ticks: u64,
    status: String,
    namespace: Option<u64>,
    wchan: Option<String>,
}

impl ProcessSample {
    pub(crate) fn describe(&self) -> String {
        let Self {
            pid,
            start_ticks,
            namespace,
            wchan,
            status,
        } = self;
        format!(
            "pid={pid} start_ticks={start_ticks} pidns={namespace:?} wchan={:?} {}",
            wchan.as_deref().map(str::trim),
            fields(status)
        )
    }
}

pub(crate) fn process(pid: u32) -> Option<ProcessSample> {
    process_at_start(pid, read_start_time(pid)?)
}

fn process_at_start(pid: u32, start_ticks: u64) -> Option<ProcessSample> {
    let path = format!("/proc/{pid}");
    let status = read(format!("{path}/status"))?;
    let namespace = fs::metadata(format!("{path}/ns/pid")).ok().map(|m| m.ino());
    let wchan = read(format!("{path}/wchan"));
    (read_start_time(pid) == Some(start_ticks)).then_some(ProcessSample {
        pid,
        start_ticks,
        status,
        namespace,
        wchan,
    })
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
    start_ticks: u64,
    status: String,
    command: Option<OwnedFd>,
}

impl Member {
    fn capture(pid: u32, helper: u32) -> Option<Self> {
        let start_ticks = read_start_time(pid)?;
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
        (read_start_time(pid) == Some(start_ticks)).then_some(Self {
            pid,
            start_ticks,
            status,
            command,
        })
    }

    fn observe(&self) -> MemberSample {
        let sampled_unix_us = sampled_unix_us();
        let observation = (read_start_time(self.pid) == Some(self.start_ticks))
            .then(|| process_at_start(self.pid, self.start_ticks))
            .flatten();
        // WNOWAIT observes a waitable exit without taking it from its owner.
        let wait = self.command.as_ref().map(|fd| {
            waitid(
                WaitId::PidFd(fd.as_fd()),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )
            .map(|status| status.map(|s| (s.exit_status(), s.terminating_signal())))
        });
        MemberSample {
            sampled_unix_us,
            observation,
            wait,
        }
    }
}

type WaitSample = Option<rustix::io::Result<Option<(Option<i32>, Option<i32>)>>>;

struct MemberSample {
    sampled_unix_us: Option<u128>,
    observation: Option<ProcessSample>,
    wait: WaitSample,
}

struct Snapshot {
    started_at: Instant,
    captured_in: Duration,
    sampled_unix_us: Option<u128>,
    members: Vec<MemberSample>,
}

impl Snapshot {
    fn report(&self, stage: &str, probe: &ExecTimeout, waited_at: Instant) {
        let helper = probe.helper;
        let sampled_unix_us = self.sampled_unix_us;
        let since_wait = self.started_at.duration_since(waited_at);
        let captured_in = self.captured_in;
        tracing::debug!(target: "cri_exec_timeout", stage, helper, ?sampled_unix_us, ?since_wait, ?captured_in, tracked = self.members.len(), "timeout snapshot");
        for (member, sample) in probe.members.iter().zip(&self.members) {
            let pid = member.pid;
            let start_ticks = member.start_ticks;
            let sampled_unix_us = sample.sampled_unix_us;
            let observation = sample.observation.as_ref().map(ProcessSample::describe);
            let wait = &sample.wait;
            tracing::debug!(target: "cri_exec_timeout", stage, helper, pid, start_ticks, ?sampled_unix_us, ?observation, ?wait, "timeout member");
        }
    }
}

pub(crate) struct ExecTimeout {
    started_at: Instant,
    sampled_unix_us: Option<u128>,
    helper: u32,
    members: Vec<Member>,
}

impl ExecTimeout {
    pub(crate) fn capture(helper: u32) -> Self {
        let started_at = Instant::now();
        let sampled_unix_us = sampled_unix_us();
        let members = cgroup_members(helper)
            .unwrap_or_else(|| vec![helper])
            .into_iter()
            .filter_map(|pid| Member::capture(pid, helper))
            .collect();
        Self {
            started_at,
            sampled_unix_us,
            helper,
            members,
        }
    }

    fn snapshot(&self) -> Snapshot {
        let started_at = Instant::now();
        let sampled_unix_us = sampled_unix_us();
        let members = self.members.iter().map(Member::observe).collect();
        Snapshot {
            started_at,
            captured_in: started_at.elapsed(),
            sampled_unix_us,
            members,
        }
    }

    pub(crate) fn after_wait(
        mut self,
        signal_started_at: Instant,
        signal: Option<TerminationAttempt>,
        waited: io::Result<ExitStatus>,
    ) {
        let waited_at = Instant::now();
        // Observe the command before the other cgroup members.
        self.members
            .sort_unstable_by_key(|member| member.command.is_none());
        let immediate = self.snapshot();
        let later = Arc::new(self);
        let early = Arc::clone(&later);
        // Sample the first short interval before these reports can contend for the console.
        report_after(waited_at + QUIET_WINDOW, move || {
            let delayed = early.snapshot();
            early.report_kill_and_wait(signal_started_at, signal, waited_at, waited);
            immediate.report("after helper wait", &early, waited_at);
            delayed.report("after helper wait + 100 ms", &early, waited_at);
        });
        report_after(waited_at + Duration::from_millis(10_100), move || {
            later
                .snapshot()
                .report("after helper wait + 10.1 s", &later, waited_at);
        });
    }

    fn report_kill_and_wait(
        &self,
        signal_started_at: Instant,
        signal: Option<TerminationAttempt>,
        waited_at: Instant,
        waited: io::Result<ExitStatus>,
    ) {
        let helper = self.helper;
        let probe_started_unix_us = self.sampled_unix_us;
        let signal_after_probe_start = signal_started_at.duration_since(self.started_at);
        let wait_after_probe_start = waited_at.duration_since(self.started_at);
        tracing::debug!(target: "cri_exec_timeout", helper, ?probe_started_unix_us, ?signal_after_probe_start, ?wait_after_probe_start, tracked = self.members.len(), "timeout probe timing");
        for member in &self.members {
            let pid = member.pid;
            let start_ticks = member.start_ticks;
            let status = fields(&member.status);
            let pidfd = member.command.is_some();
            tracing::debug!(target: "cri_exec_timeout", helper, pid, start_ticks, %status, pidfd, "before helper SIGKILL member");
        }
        if let Some((pid, pgid, result)) = signal {
            tracing::debug!(target: "cri_exec_timeout", %pid, ?pgid, ?result, "helper SIGKILL");
        }
        tracing::debug!(target: "cri_exec_timeout", helper, ?waited, "helper wait returned");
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
