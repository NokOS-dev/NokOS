//! Read-only snapshots to correlate CRI signals and exec waits with Linux procfs.

use std::fs::File;
use std::io::Read;

const MAX_FILE: u64 = 8192;
const MAX_CHILDREN: usize = 16;

pub(crate) fn enabled() -> bool {
    tracing::enabled!(target: "cri_lifecycle", tracing::Level::DEBUG)
}

fn read(pid: u32, file: &str) -> Option<String> {
    let mut bytes = Vec::new();
    File::open(format!("/proc/{pid}/{file}"))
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
    let status = read(pid, "status")?;
    let fields: Vec<_> = status
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| keys.contains(key))
        .map(|(key, value)| format!("{key}={}", value.trim()))
        .collect();
    let start = nok_common::proc_stat::read_start_time(pid);
    let wchan = read(pid, "wchan").unwrap_or_default();
    Some(format!(
        "pid={pid} start={start:?} wchan={} {}",
        wchan.trim(),
        fields.join(" ")
    ))
}

/// IDs here are observations only. Signal delivery still uses the existing
/// helper/group path. The start ticks distinguish a replacement PID in logs.
pub(crate) struct ExecTimeout {
    helper: u32,
    children: Vec<u32>,
}

impl ExecTimeout {
    pub(crate) fn capture(helper: u32) -> Self {
        let listed = read(helper, &format!("task/{helper}/children"));
        let children: Vec<u32> = listed
            .as_deref()
            .unwrap_or_default()
            .split_ascii_whitespace()
            .take(MAX_CHILDREN)
            .filter_map(|pid| pid.parse().ok())
            .collect();
        let processes: Vec<_> = children.iter().copied().map(process).collect();
        tracing::debug!(
            target: "cri_lifecycle",
            helper, helper_process = ?process(helper), ?children, ?processes,
            "exec timeout before kill"
        );
        Self { helper, children }
    }

    pub(crate) fn after_wait(self) {
        let helper = self.helper;
        let children = self.children;
        let processes: Vec<_> = children.iter().copied().map(process).collect();
        tracing::debug!(
            target: "cri_lifecycle",
            helper, helper_process = ?process(helper), ?children, ?processes,
            "exec timeout after helper wait"
        );
    }
}
