//! Shared CRI conversion of cgroup v2 resource statistics.

use nok_runtime::cgroup::Stats;

use crate::v1::{CpuUsage, MemoryUsage, PsiData, PsiStats, UInt64Value};

fn pressure(value: nok_runtime::cgroup::Pressure) -> PsiStats {
    fn line(value: nok_runtime::cgroup::PressureLine) -> PsiData {
        PsiData {
            total: value.total_usec.saturating_mul(1_000),
            avg10: f64::from(value.avg10) / 100.0,
            avg60: f64::from(value.avg60) / 100.0,
            avg300: f64::from(value.avg300) / 100.0,
        }
    }
    PsiStats {
        some: Some(line(value.some)),
        full: value.full.map(line),
    }
}

pub(crate) fn cpu_usage(stats: &Stats, timestamp: i64) -> CpuUsage {
    CpuUsage {
        timestamp,
        usage_core_nano_seconds: Some(UInt64Value {
            value: stats.cpu.usage_usec.saturating_mul(1_000),
        }),
        usage_nano_cores: None,
        psi: stats.cpu_pressure.map(pressure),
    }
}

pub(crate) fn memory_usage(stats: &Stats, timestamp: i64) -> MemoryUsage {
    let working_set = stats.memory.working_set();
    MemoryUsage {
        timestamp,
        working_set_bytes: Some(UInt64Value { value: working_set }),
        available_bytes: stats.memory.limit.map(|limit| UInt64Value {
            value: limit.saturating_sub(working_set),
        }),
        usage_bytes: Some(UInt64Value {
            value: stats.memory.current,
        }),
        rss_bytes: None,
        page_faults: None,
        major_page_faults: None,
        psi: stats.memory_pressure.map(pressure),
    }
}
