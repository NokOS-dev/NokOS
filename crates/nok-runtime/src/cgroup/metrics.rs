//! Presence-preserving observations from the CPU, memory, and pids controllers.

use super::PidsStats;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuMetrics {
    pub usage_usec: Option<u64>,
    pub user_usec: Option<u64>,
    pub system_usec: Option<u64>,
    pub periods: Option<u64>,
    pub throttled_periods: Option<u64>,
    pub throttled_usec: Option<u64>,
    pub period_usec: Option<u64>,
    pub weight: Option<u64>,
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
    pub mapped_file: Option<u64>,
    pub page_faults: Option<u64>,
    pub major_faults: Option<u64>,
    pub swap_current: Option<u64>,
    /// None means the file was absent, not that it was unlimited.
    pub swap_limit: Option<Limit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Finite(u64),
    Unlimited,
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

/// The CPU and memory counters shared by a dedicated Pod cgroup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PodMetricStats {
    pub cpu_usage_usec: u64,
    pub memory_current: u64,
    pub memory_working_set: u64,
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
        let peak = optional(&read, "memory.peak", number)?;
        let period = optional(&read, "cpu.max", cpu_period)?;
        let weight = optional(&read, "cpu.weight", cpu_weight)?;
        let swap_current = optional(&read, "memory.swap.current", number)?;
        let swap_limit = optional(&read, "memory.swap.max", limit)?;
        Ok(MetricStats {
            cpu: CpuMetrics {
                usage_usec: get(&cpu, "usage_usec"),
                user_usec: get(&cpu, "user_usec"),
                system_usec: get(&cpu, "system_usec"),
                periods: get(&cpu, "nr_periods"),
                throttled_periods: get(&cpu, "nr_throttled"),
                throttled_usec: get(&cpu, "throttled_usec"),
                period_usec: period,
                weight,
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
                mapped_file: get(&memory, "file_mapped"),
                page_faults: get(&memory, "pgfault"),
                major_faults: get(&memory, "pgmajfault"),
                swap_current,
                swap_limit,
            },
            pids: PidsStats {
                current: number(&read("pids.current")?, "pids.current")?,
                limit: value(&read("pids.max")?, "pids.max")?,
            },
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn pod(read: impl Fn(&str) -> io::Result<Vec<u8>>) -> io::Result<PodMetricStats> {
        let cpu = read("cpu.stat")?;
        let memory = read("memory.stat")?;
        let usage = get(&keys(&cpu, "cpu.stat")?, "usage_usec")
            .ok_or_else(|| invalid("cpu.stat", "missing usage_usec"))?;
        let inactive = get(&keys(&memory, "memory.stat")?, "inactive_file")
            .ok_or_else(|| invalid("memory.stat", "missing inactive_file"))?;
        let current = number(&read("memory.current")?, "memory.current")?;
        Ok(PodMetricStats {
            cpu_usage_usec: usage,
            memory_current: current,
            memory_working_set: current.saturating_sub(inactive),
        })
    }

    fn optional<T>(
        read: &impl Fn(&str) -> io::Result<Vec<u8>>,
        name: &str,
        parse: fn(&[u8], &str) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        match read(name) {
            Ok(data) => parse(&data, name).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn cpu_period(data: &[u8], name: &str) -> io::Result<u64> {
        let text = std::str::from_utf8(data).map_err(|error| invalid(name, error))?;
        let mut fields = text.split_ascii_whitespace();
        let (Some(quota), Some(period), None) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(invalid(name, "expected quota and period"));
        };
        limit(quota.as_bytes(), name)?;
        let period = number(period.as_bytes(), name)?;
        if period == 0 {
            return Err(invalid(name, "period must be positive"));
        }
        Ok(period)
    }

    fn cpu_weight(data: &[u8], name: &str) -> io::Result<u64> {
        let weight = number(data, name)?;
        if !(1..=10_000).contains(&weight) {
            return Err(invalid(name, "weight must be in 1..=10000"));
        }
        Ok(weight)
    }

    fn limit(data: &[u8], name: &str) -> io::Result<Limit> {
        Ok(value(data, name)?.map_or(Limit::Unlimited, Limit::Finite))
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
    read::sample(|name| read_file(cgroup, name))
}

/// Reads only the counters reported for a dedicated Pod cgroup.
#[cfg(target_os = "linux")]
pub fn read_pod_metric_stats(
    cgroup: std::os::fd::BorrowedFd<'_>,
) -> std::io::Result<PodMetricStats> {
    read::pod(|name| read_file(cgroup, name))
}

#[cfg(target_os = "linux")]
fn read_file(cgroup: std::os::fd::BorrowedFd<'_>, name: &str) -> std::io::Result<Vec<u8>> {
    use rustix::fs::{Mode, OFlags, openat};
    use std::fs::File;
    use std::io;

    let open = || {
        let fd = openat(
            cgroup,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        super::sys::read_bounded(File::from(fd))
    };
    open().map_err(|error: io::Error| io::Error::new(error.kind(), format!("{name}: {error}")))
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
    fn reads_real_swap_and_cpu_controls_without_defaults() {
        let with_controls = |name: &str| {
            Ok(match name {
                "cpu.max" => b"20000 100000
"
                .to_vec(),
                "cpu.weight" => b"100
"
                .to_vec(),
                "memory.swap.current" => b"0
"
                .to_vec(),
                "memory.swap.max" => b"max
"
                .to_vec(),
                "memory.stat" => b"file_mapped 12
pgfault 80
pgmajfault 1
"
                .to_vec(),
                _ => return files(name),
            })
        };
        let sample = read::sample(with_controls).unwrap();
        assert_eq!(sample.cpu.period_usec, Some(100_000));
        assert_eq!(sample.cpu.weight, Some(100));
        assert_eq!(sample.memory.mapped_file, Some(12));
        assert_eq!(sample.memory.page_faults, Some(80));
        assert_eq!(sample.memory.major_faults, Some(1));
        assert_eq!(sample.memory.swap_current, Some(0));
        assert_eq!(sample.memory.swap_limit, Some(Limit::Unlimited));
        let absent = read::sample(files).unwrap();
        assert_eq!(absent.memory.swap_current, None);
        assert_eq!(absent.memory.swap_limit, None);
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
