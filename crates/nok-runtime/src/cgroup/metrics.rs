//! Presence-preserving counters from the CPU, memory, and pids controllers.

use super::PidsStats;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuMetrics {
    pub usage_usec: Option<u64>,
    pub user_usec: Option<u64>,
    pub system_usec: Option<u64>,
    pub periods: Option<u64>,
    pub throttled_periods: Option<u64>,
    pub throttled_usec: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryMetrics {
    pub current: u64,
    pub peak: Option<u64>,
    /// None means that the kernel reported an unlimited memory.max.
    pub limit: Option<u64>,
    pub file: Option<u64>,
    pub anon: Option<u64>,
    pub kernel: Option<u64>,
    pub inactive_file: Option<u64>,
    pub limit_events: Option<u64>,
    pub oom_events: Option<u64>,
}

impl MemoryMetrics {
    pub fn working_set(&self) -> Option<u64> {
        self.inactive_file
            .map(|inactive| self.current.saturating_sub(inactive))
    }
}

/// A sample from a single, already identified cgroup. An absent keyed
/// observation is distinct from a counter the kernel reported as zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricStats {
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub pids: PidsStats,
}

#[cfg(any(target_os = "linux", test))]
mod read {
    use std::collections::HashSet;
    use std::io;

    use super::*;
    use crate::cgroup::parse;

    pub(super) fn sample(read: impl Fn(&str) -> io::Result<Vec<u8>>) -> io::Result<MetricStats> {
        let cpu = read("cpu.stat")?;
        let memory = read("memory.stat")?;
        let events = read("memory.events")?;
        let cpu = keys(&cpu, "cpu.stat")?;
        let memory = keys(&memory, "memory.stat")?;
        let events = keys(&events, "memory.events")?;
        let peak = match read("memory.peak") {
            Ok(data) => Some(number(&data, "memory.peak")?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(MetricStats {
            cpu: CpuMetrics {
                usage_usec: get(&cpu, "usage_usec"),
                user_usec: get(&cpu, "user_usec"),
                system_usec: get(&cpu, "system_usec"),
                periods: get(&cpu, "nr_periods"),
                throttled_periods: get(&cpu, "nr_throttled"),
                throttled_usec: get(&cpu, "throttled_usec"),
            },
            memory: MemoryMetrics {
                current: number(&read("memory.current")?, "memory.current")?,
                peak,
                limit: value(&read("memory.max")?, "memory.max")?,
                file: get(&memory, "file"),
                anon: get(&memory, "anon"),
                kernel: get(&memory, "kernel"),
                inactive_file: get(&memory, "inactive_file"),
                limit_events: get(&events, "max"),
                oom_events: get(&events, "oom"),
            },
            pids: PidsStats {
                current: number(&read("pids.current")?, "pids.current")?,
                limit: value(&read("pids.max")?, "pids.max")?,
            },
        })
    }

    fn keys<'a>(data: &'a [u8], name: &str) -> io::Result<Vec<(&'a str, u64)>> {
        let pairs = parse::keyed(data).map_err(|error| invalid(name, error))?;
        let mut seen = HashSet::new();
        if pairs.iter().any(|(key, _)| !seen.insert(*key)) {
            return Err(invalid(name, "duplicate cgroup counter"));
        }
        Ok(pairs)
    }

    fn get(pairs: &[(&str, u64)], key: &str) -> Option<u64> {
        pairs.iter().find(|pair| pair.0 == key).map(|pair| pair.1)
    }

    fn value(data: &[u8], name: &str) -> io::Result<Option<u64>> {
        parse::value(data).map_err(|error| invalid(name, error))
    }

    fn number(data: &[u8], name: &str) -> io::Result<u64> {
        value(data, name)?.ok_or_else(|| invalid(name, "expected a number, found max"))
    }

    fn invalid(name: &str, error: impl std::fmt::Display) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, format!("{name}: {error}"))
    }
}

/// Reads statistics relative to a cgroup directory already pinned by the
/// caller. The caller owns the association between the FD and the workload.
#[cfg(target_os = "linux")]
pub fn read_metric_stats(cgroup: std::os::fd::BorrowedFd<'_>) -> std::io::Result<MetricStats> {
    use rustix::fs::{Mode, OFlags, openat};
    use std::fs::File;
    use std::io;

    read::sample(|name| {
        let inner = || {
            let fd = openat(
                cgroup,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )?;
            super::sys::read_bounded(File::from(fd))
        };
        inner().map_err(|error: io::Error| io::Error::new(error.kind(), format!("{name}: {error}")))
    })
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    fn files(name: &str) -> io::Result<Vec<u8>> {
        Ok(match name {
            "cpu.stat" => b"usage_usec 1234567\nuser_usec 0\nnr_periods 9\n".to_vec(),
            "memory.stat" => b"anon 0\nfile 100\ninactive_file 300\n".to_vec(),
            "memory.events" => b"oom 0\n".to_vec(),
            "memory.current" => b"200\n".to_vec(),
            "memory.max" | "pids.max" => b"max\n".to_vec(),
            "pids.current" => b"1\n".to_vec(),
            _ => return Err(io::ErrorKind::NotFound.into()),
        })
    }

    #[test]
    fn keeps_zero_distinct_from_absent_metrics() {
        let sample = read::sample(files).unwrap();
        assert_eq!(sample.cpu.user_usec, Some(0));
        assert_eq!(sample.cpu.throttled_usec, None);
        assert_eq!(sample.memory.anon, Some(0));
        assert_eq!(sample.memory.peak, None);
        assert_eq!(sample.memory.limit, None);
        assert_eq!(sample.memory.working_set(), Some(0));
        assert_eq!(sample.memory.oom_events, Some(0));
        assert_eq!(sample.memory.limit_events, None);
        assert_eq!(
            sample.pids,
            PidsStats {
                current: 1,
                limit: None
            }
        );
    }

    #[test]
    fn rejects_duplicate_counters_and_unreadable_optional_files() {
        let duplicate = |name: &str| {
            if name == "cpu.stat" {
                return Ok(b"usage_usec 1\nusage_usec 2\n".to_vec());
            }
            files(name)
        };
        let error = read::sample(duplicate).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("cpu.stat"));

        let denied = |name: &str| {
            if name == "memory.peak" {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            files(name)
        };
        assert_eq!(
            read::sample(denied).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
        );
    }
}
