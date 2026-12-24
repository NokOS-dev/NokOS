//! Read-only snapshots to correlate CRI signals and exec waits with Linux procfs.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

const MAX_FILE: u64 = 8192;
const MAX_MEMBERS: usize = 16;

pub(crate) fn enabled() -> bool {
    tracing::enabled!(target: "cri_lifecycle", tracing::Level::DEBUG)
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

/// Only selected status fields. Never read the arguments or environment.
pub(crate) fn process(pid: u32) -> Option<String> {
    let keys = [
        "Name", "State", "PPid", "NSpid", "NSpgid", "SigPnd", "ShdPnd", "SigBlk", "SigIgn",
        "SigCgt",
    ];
    let status = read(format!("/proc/{pid}/status"))?;
    let fields: Vec<_> = status
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| keys.contains(key))
        .map(|(key, value)| format!("{key}={}", value.trim()))
        .collect();
    let start = nok_common::proc_stat::read_start_time(pid);
    let wchan = read(format!("/proc/{pid}/wchan")).unwrap_or_default();
    Some(format!(
        "pid={pid} start={start:?} wchan={} {}",
        wchan.trim(),
        fields.join(" ")
    ))
}

/// Identify candidates before the signal. cgroup.procs may omit zombies
/// afterwards, so look up the same observed PIDs in procfs at each stage.
fn cgroup_members(pid: u32) -> Option<Vec<u32>> {
    let cgroups = read(format!("/proc/{pid}/cgroup"))?;
    let path = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
    let relative = Path::new(path).strip_prefix("/").ok()?;
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let procs = Path::new("/sys/fs/cgroup")
        .join(relative)
        .join("cgroup.procs");
    let pids: Vec<u32> = read(procs)?
        .split_ascii_whitespace()
        .take(MAX_MEMBERS)
        .filter_map(|pid| pid.parse().ok())
        .collect();
    // Avoid sampling unrelated jobs if the helper has not entered its cgroup.
    (pids.contains(&pid) && !relative.as_os_str().is_empty()).then_some(pids)
}

/// IDs are observations only. The start ticks distinguish a replacement PID.
pub(crate) struct ExecTimeout {
    helper: u32,
    members: Option<Vec<u32>>,
}

impl ExecTimeout {
    pub(crate) fn capture(helper: u32) -> Self {
        let evidence = Self {
            helper,
            members: cgroup_members(helper),
        };
        evidence.snapshot("before kill");
        evidence
    }

    pub(crate) fn snapshot(&self, stage: &str) {
        let helper = self.helper;
        let members = self.members.as_deref();
        let processes = members.map(|pids| pids.iter().copied().map(process).collect::<Vec<_>>());
        tracing::debug!(
            target: "cri_lifecycle",
            stage, helper, ?members, ?processes, "exec timeout snapshot"
        );
    }
}
