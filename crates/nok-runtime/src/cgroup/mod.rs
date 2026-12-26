//! cgroup v2 limits and statistics (WBS 2.9, #68).
//!
//! Layout: nok-init and nokd stay in the root cgroup. A container gets a leaf
//! cgroup, `/nok/<id>` by default or `linux.cgroupsPath` (in Phase 3, below
//! the Pod cgroup that kubelet passes as `cgroup_parent`). nokd turns on
//! [`CONTROLLERS`] from the root down to the container's parent, writes the
//! limits, and only then starts the helper that joins the cgroup.
//!
//! [`limit_files`] turns OCI `linux.resources` into cgroup v2 files and is
//! pure. [`parse`] reads statistics files. The functions that read and write
//! the cgroup tree only use plain file operations, so they are tested on a
//! directory that looks like one.

pub mod io_metrics;
pub mod metrics;
pub mod parse;
mod sys;

pub use sys::{apply, children, prepare_parents, read_events, read_stats, update};

use crate::config::{ConfigError, Resources};
pub use parse::{Pressure, PressureLine};

/// Required controllers for container cgroups. The I/O controller is
/// enabled separately when available for accounting (ADR-029).
pub const CONTROLLERS: &[&str] = &["cpuset", "cpu", "memory", "pids"];

/// Default `cpu.max` period, in microseconds.
pub const DEFAULT_PERIOD: u64 = 100_000;

/// Where `linux.resources.unified` may write.
const UNIFIED_PREFIXES: &[&str] = &["memory.", "cpu.", "pids.", "cpuset."];

/// Longest value accepted for a cgroup file.
const MAX_VALUE: usize = 4096;

fn fail(field: impl Into<String>, reason: impl Into<String>) -> ConfigError {
    ConfigError::Resource {
        field: field.into(),
        reason: reason.into(),
    }
}

/// The cgroup files and values for `resources`, in the order to write them.
///
/// Besides the limits it always sets `memory.oom.group` to 1, so the kernel
/// kills the whole container on OOM rather than one of its processes;
/// `unified` can turn that off. `unified` entries come last and replace a file
/// the other fields set.
pub fn limit_files(resources: Option<&Resources>) -> Result<Vec<(String, String)>, ConfigError> {
    resource_files(resources, true)
}

fn resource_files(
    resources: Option<&Resources>,
    creating: bool,
) -> Result<Vec<(String, String)>, ConfigError> {
    let mut files: Vec<(String, String)> = Vec::new();
    let mut set = |name: &str, value: String| files.push((name.to_owned(), value));
    let empty = Resources::default();
    let r = resources.unwrap_or(&empty);

    if let Some(cpu) = &r.cpu {
        for (name, field, list) in [
            ("cpuset.cpus", "cpu.cpus", &cpu.cpus),
            ("cpuset.mems", "cpu.mems", &cpu.mems),
        ] {
            if let Some(list) = list {
                check_list(list).map_err(|reason| fail(field, reason))?;
                set(name, list.clone());
            }
        }
    }

    if let Some(memory) = &r.memory {
        if let Some(reservation) = memory.reservation {
            set("memory.low", bytes(reservation, "memory.reservation")?);
        }
        if let Some(limit) = memory.limit {
            set("memory.max", bytes(limit, "memory.limit")?);
        }
        if let Some(swap) = memory.swap {
            set("memory.swap.max", swap_max(swap, memory.limit)?);
        }
    }
    if creating {
        set("memory.oom.group", "1".to_owned());
    }

    if let Some(cpu) = &r.cpu {
        if let Some(shares) = cpu.shares
            && shares != 0
        {
            set("cpu.weight", cpu_weight(shares).to_string());
        }
        if cpu.quota.is_some() || cpu.period.is_some() {
            let period = cpu.period.unwrap_or(DEFAULT_PERIOD);
            if !(1_000..=1_000_000).contains(&period) {
                return Err(fail("cpu.period", "must be 1000 to 1000000 µs"));
            }
            let quota = match cpu.quota {
                None | Some(-1) => "max".to_owned(),
                Some(q) if q >= 1_000 => q.to_string(),
                Some(_) => return Err(fail("cpu.quota", "must be -1 or at least 1000 µs")),
            };
            set("cpu.max", format!("{quota} {period}"));
        }
    }

    if let Some(limit) = r.pids.as_ref().and_then(|p| p.limit) {
        let value = if limit > 0 {
            limit.to_string()
        } else {
            "max".to_owned()
        };
        set("pids.max", value);
    }

    for (name, value) in &r.unified {
        check_unified(name, value)?;
        files.retain(|(n, _)| n != name);
        files.push((name.clone(), value.clone()));
    }
    Ok(files)
}

/// A memory size: positive bytes, or -1 for `max`.
fn bytes(value: i64, field: &str) -> Result<String, ConfigError> {
    match value {
        -1 => Ok("max".to_owned()),
        v if v >= 0 => Ok(v.to_string()),
        _ => Err(fail(field, "must be -1 or at least 0")),
    }
}

/// OCI `swap` is memory plus swap; cgroup v2 `memory.swap.max` is swap alone.
fn swap_max(swap: i64, limit: Option<i64>) -> Result<String, ConfigError> {
    match (swap, limit) {
        (-1, _) => Ok("max".to_owned()),
        (s, Some(l)) if l >= 0 && s >= l => Ok((s - l).to_string()),
        _ => Err(fail(
            "memory.swap",
            "must be -1, or at least memory.limit when that is set",
        )),
    }
}

/// `cpu.shares` (cgroup v1, 2 to 262144) → `cpu.weight` (1 to 10000).
///
/// The quadratic formula crun introduced in 1.23 (#68 decision 3): 2 → 1,
/// 1024 → 100 (the cgroup default), 262144 → 10000. The older linear formula
/// mapped 1024 to 39, below a sibling with the default weight.
pub fn cpu_weight(shares: u64) -> u64 {
    let shares = shares.clamp(2, 262_144);
    // Below 2^53, so exact as f64.
    #[allow(clippy::cast_precision_loss)]
    let l = (shares as f64).log2();
    // (l² + 125 l) / 612 − 7/34, with 7/34 = 126/612 so that powers of two
    // land on whole exponents.
    let exponent = (l * l + 125.0 * l - 126.0) / 612.0;
    let weight = 10f64.powf(exponent);
    // Snap values a rounding error away from a whole number, then round up.
    let nearest = weight.round();
    let weight = if (weight - nearest).abs() < 1e-9 {
        nearest
    } else {
        weight.ceil()
    };
    // Within 1..=10000 by the clamp above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let weight = weight as u64;
    weight.clamp(1, 10_000)
}

/// A CPU or memory node list such as `0-3,6`.
fn check_list(list: &str) -> Result<(), &'static str> {
    let ok = !list.is_empty()
        && list.len() <= MAX_VALUE
        && list.split(',').all(|part| {
            let mut ends = part.splitn(2, '-');
            let number = |n: &str| {
                if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                n.parse::<u32>().ok()
            };
            let Some(first) = ends.next().and_then(number) else {
                return false;
            };
            ends.next()
                .is_none_or(|n| number(n).is_some_and(|last| last >= first))
        });
    if ok {
        Ok(())
    } else {
        Err("must be a list such as 0-3,6")
    }
}

fn check_unified(name: &str, value: &str) -> Result<(), ConfigError> {
    let field = || format!("unified.{name}");
    let prefixed = UNIFIED_PREFIXES
        .iter()
        .any(|p| name.len() > p.len() && name.starts_with(p));
    let clean = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_');
    if !prefixed || !clean || name.contains("..") {
        return Err(fail(
            field(),
            "only memory.*, cpu.*, pids.* and cpuset.* files may be set",
        ));
    }
    if value.is_empty() || value.len() > MAX_VALUE || value.contains(['\n', '\0']) {
        return Err(fail(field(), "value must be one line of up to 4096 bytes"));
    }
    Ok(())
}

fn get(pairs: &[(&str, u64)], key: &str) -> u64 {
    pairs
        .iter()
        .find_map(|(k, v)| (*k == key).then_some(*v))
        .unwrap_or(0)
}

/// `memory.events`: how often the cgroup hit each limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryEvents {
    pub low: u64,
    pub high: u64,
    pub max: u64,
    pub oom: u64,
    pub oom_kill: u64,
    pub oom_group_kill: u64,
}

impl MemoryEvents {
    pub fn from_keyed(pairs: &[(&str, u64)]) -> Self {
        Self {
            low: get(pairs, "low"),
            high: get(pairs, "high"),
            max: get(pairs, "max"),
            oom: get(pairs, "oom"),
            oom_kill: get(pairs, "oom_kill"),
            oom_group_kill: get(pairs, "oom_group_kill"),
        }
    }

    /// Whether the OOM killer killed a process of the cgroup.
    pub fn oom_killed(&self) -> bool {
        self.oom_kill > 0 || self.oom_group_kill > 0
    }
}

/// Memory use, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryStats {
    pub current: u64,
    /// `memory.peak`; `None` if the kernel has no such file.
    pub peak: Option<u64>,
    /// `memory.max`; `None` for no limit.
    pub limit: Option<u64>,
    pub anon: u64,
    pub file: u64,
    pub kernel: u64,
    pub shmem: u64,
    pub inactive_file: u64,
    pub events: MemoryEvents,
}

impl MemoryStats {
    /// What kubelet calls the working set: usage less inactive page cache.
    pub fn working_set(&self) -> u64 {
        self.current.saturating_sub(self.inactive_file)
    }
}

/// `cpu.stat`, in microseconds and periods.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuStats {
    pub usage_usec: u64,
    pub user_usec: u64,
    pub system_usec: u64,
    pub nr_periods: u64,
    pub nr_throttled: u64,
    pub throttled_usec: u64,
}

impl CpuStats {
    pub fn from_keyed(pairs: &[(&str, u64)]) -> Self {
        Self {
            usage_usec: get(pairs, "usage_usec"),
            user_usec: get(pairs, "user_usec"),
            system_usec: get(pairs, "system_usec"),
            nr_periods: get(pairs, "nr_periods"),
            nr_throttled: get(pairs, "nr_throttled"),
            throttled_usec: get(pairs, "throttled_usec"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PidsStats {
    pub current: u64,
    /// `pids.max`; `None` for no limit.
    pub limit: Option<u64>,
}

/// A cgroup's statistics, shaped for CRI `ContainerStats` (Phase 3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub memory: MemoryStats,
    pub cpu: CpuStats,
    pub pids: PidsStats,
    /// `None` if the kernel has no PSI files.
    pub memory_pressure: Option<Pressure>,
    pub cpu_pressure: Option<Pressure>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::{Cpu, Memory, Pids};

    fn files(r: &Resources) -> Vec<(String, String)> {
        limit_files(Some(r)).unwrap()
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn no_resources_still_kill_the_whole_group_on_oom() {
        assert_eq!(limit_files(None), Ok(pairs(&[("memory.oom.group", "1")])));
    }

    #[test]
    fn every_field_maps_to_its_file() {
        let r = Resources {
            memory: Some(Memory {
                limit: Some(64 << 20),
                reservation: Some(32 << 20),
                swap: Some(64 << 20),
            }),
            cpu: Some(Cpu {
                shares: Some(1024),
                quota: Some(50_000),
                period: Some(200_000),
                cpus: Some("0-1,3".to_owned()),
                mems: Some("0".to_owned()),
            }),
            pids: Some(Pids { limit: Some(100) }),
            unified: BTreeMap::new(),
        };
        assert_eq!(
            files(&r),
            pairs(&[
                ("cpuset.cpus", "0-1,3"),
                ("cpuset.mems", "0"),
                ("memory.low", "33554432"),
                ("memory.max", "67108864"),
                ("memory.swap.max", "0"),
                ("memory.oom.group", "1"),
                ("cpu.weight", "100"),
                ("cpu.max", "50000 200000"),
                ("pids.max", "100"),
            ])
        );
    }

    #[test]
    fn minus_one_and_zero_mean_no_limit_where_oci_says_so() {
        let r = Resources {
            memory: Some(Memory {
                limit: Some(-1),
                reservation: Some(-1),
                swap: Some(-1),
            }),
            cpu: Some(Cpu {
                shares: Some(0),
                quota: Some(-1),
                ..Cpu::default()
            }),
            pids: Some(Pids { limit: Some(0) }),
            unified: BTreeMap::new(),
        };
        assert_eq!(
            files(&r),
            pairs(&[
                ("memory.low", "max"),
                ("memory.max", "max"),
                ("memory.swap.max", "max"),
                ("memory.oom.group", "1"),
                ("cpu.max", "max 100000"),
                ("pids.max", "max"),
            ])
        );
        let period_only = Resources {
            cpu: Some(Cpu {
                period: Some(50_000),
                ..Cpu::default()
            }),
            ..Resources::default()
        };
        assert!(files(&period_only).contains(&("cpu.max".to_owned(), "max 50000".to_owned())));
    }

    #[test]
    fn bad_values_are_refused() {
        let memory = |limit, swap| Resources {
            memory: Some(Memory {
                limit,
                reservation: None,
                swap,
            }),
            ..Resources::default()
        };
        let cpu = |quota, period| Resources {
            cpu: Some(Cpu {
                quota,
                period,
                ..Cpu::default()
            }),
            ..Resources::default()
        };
        let list = |cpus: &str| Resources {
            cpu: Some(Cpu {
                cpus: Some(cpus.to_owned()),
                ..Cpu::default()
            }),
            ..Resources::default()
        };
        for bad in [
            memory(Some(-2), None),
            memory(Some(100), Some(50)),
            memory(None, Some(100)),
            cpu(Some(0), None),
            cpu(Some(999), None),
            cpu(Some(-2), None),
            cpu(None, Some(999)),
            cpu(None, Some(1_000_001)),
            list(""),
            list("0-"),
            list("a"),
            list("0,,1"),
            list("0-1-2"),
            list("3-1"),
            list("4294967296"),
        ] {
            assert!(limit_files(Some(&bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn unified_goes_last_and_replaces() {
        let r = Resources {
            memory: Some(Memory {
                limit: Some(1 << 20),
                ..Memory::default()
            }),
            unified: BTreeMap::from([
                ("memory.oom.group".to_owned(), "0".to_owned()),
                ("memory.high".to_owned(), "768K".to_owned()),
            ]),
            ..Resources::default()
        };
        assert_eq!(
            files(&r),
            pairs(&[
                ("memory.max", "1048576"),
                ("memory.high", "768K"),
                ("memory.oom.group", "0"),
            ])
        );
    }

    #[test]
    fn unified_stays_inside_the_allowed_files() {
        let with = |name: &str, value: &str| Resources {
            unified: BTreeMap::from([(name.to_owned(), value.to_owned())]),
            ..Resources::default()
        };
        for name in [
            "cgroup.procs",
            "cgroup.subtree_control",
            "io.max",
            "memory.",
            "memory",
            "memory.max/../cgroup.procs",
            "../memory.max",
            "memory..max",
            "Memory.max",
            "memory.max ",
        ] {
            assert!(limit_files(Some(&with(name, "1"))).is_err(), "{name}");
        }
        for value in ["", "1\n2", "a\0", &"1".repeat(MAX_VALUE + 1)] {
            assert!(limit_files(Some(&with("memory.high", value))).is_err());
        }
        assert!(limit_files(Some(&with("cpu.max.burst", "1000"))).is_ok());
    }

    #[test]
    fn shares_become_weights() {
        for (shares, weight) in [
            (0, 1),
            (1, 1),
            (2, 1),
            (512, 59),
            (1024, 100),
            (2048, 174),
            (262_144, 10_000),
            (u64::MAX, 10_000),
        ] {
            assert_eq!(cpu_weight(shares), weight, "shares {shares}");
        }
        let mut last = 0;
        for shares in 2..=262_144 {
            let w = cpu_weight(shares);
            assert!((1..=10_000).contains(&w) && w >= last, "shares {shares}");
            last = w;
        }
    }

    #[test]
    fn statistics_take_known_keys() {
        let events = MemoryEvents::from_keyed(&[
            ("low", 0),
            ("high", 3),
            ("max", 9),
            ("oom", 1),
            ("oom_kill", 1),
            ("oom_group_kill", 1),
            ("sock_throttled", 5),
        ]);
        assert_eq!(events.high, 3);
        assert!(events.oom_killed());
        assert!(!MemoryEvents::default().oom_killed());
        let cpu = CpuStats::from_keyed(&[("usage_usec", 10), ("nr_throttled", 2)]);
        assert_eq!(
            (cpu.usage_usec, cpu.nr_throttled, cpu.nr_periods),
            (10, 2, 0)
        );
        let memory = MemoryStats {
            current: 100,
            inactive_file: 30,
            ..MemoryStats::default()
        };
        assert_eq!(memory.working_set(), 70);
        let odd = MemoryStats {
            current: 10,
            inactive_file: 30,
            ..MemoryStats::default()
        };
        assert_eq!(odd.working_set(), 0);
    }
}
