//! Check the internal metrics conversion on the same live cgroup as ContainerStats.

use std::os::fd::AsFd;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use nok_cri::metrics::{ContainerObservation, cgroup_samples};
use nok_cri::v1::{ContainerStats, MetricType, PodSandboxConfig};
use nok_runtime::cgroup::{Stats, metrics::read_metric_stats, read_stats};
use rustix::fs::{Mode, OFlags, open};

use super::linux::Result;

pub(super) fn check(
    cgroup: &Path,
    before: Stats,
    legacy: &ContainerStats,
    sandbox: &PodSandboxConfig,
) -> Result<()> {
    let fd = open(
        cgroup,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let presence = |name| match cgroup.join(name).try_exists() {
        Ok(true) => "present",
        Ok(false) => "absent",
        Err(_) => "unknown",
    };
    println!(
        "cri-stats: cgroup files memory.swap.current={} memory.swap.max={} io.stat={}",
        presence("memory.swap.current"),
        presence("memory.swap.max"),
        presence("io.stat"),
    );

    let stats = read_metric_stats(fd.as_fd())?;
    let after = read_stats(cgroup)?;
    let cpu = stats
        .cpu
        .usage_usec
        .ok_or("missing live cpu.stat usage_usec")?;
    let inactive = stats
        .memory
        .inactive_file
        .ok_or("missing live memory.stat inactive_file")?;
    let working = stats.memory.current.saturating_sub(inactive);
    let limit = stats
        .memory
        .limit
        .ok_or("expected the fixture's finite memory.max")?;
    let threads = stats.pids.current;
    let thread_limit = stats.pids.limit.unwrap_or(0);
    if cpu == 0
        || !(before.cpu.usage_usec..=after.cpu.usage_usec).contains(&cpu)
        || stats.memory.current == 0
        || before.memory.limit != Some(limit)
        || after.memory.limit != Some(limit)
        || threads == 0
        || threads != before.pids.current
        || threads != after.pids.current
        || stats.pids.limit != after.pids.limit
    {
        return Err(format!(
            "metrics cgroup sample differs from the ContainerStats cgroup: before {before:?}, \
             observation {stats:?}, after {after:?}"
        )
        .into());
    }

    let attributes = legacy
        .attributes
        .as_ref()
        .ok_or("missing ContainerStats attributes")?;
    let container = &attributes
        .metadata
        .as_ref()
        .ok_or("missing container metadata")?
        .name;
    let pod = sandbox
        .metadata
        .as_ref()
        .ok_or("missing sandbox metadata")?;
    let observed = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let samples = cgroup_samples(&ContainerObservation {
        container,
        id: &attributes.id,
        namespace: &pod.namespace,
        pod: &pod.name,
        started: None,
        observed,
        stats: &stats,
    });

    let common = [
        container.as_str(),
        &attributes.id,
        &pod.namespace,
        &pod.name,
    ];
    let by_cpu = [common[0], "total", common[1], common[2], common[3]];
    for (name, kind, labels, value) in [
        (
            "container_cpu_usage_seconds_total",
            MetricType::Counter,
            by_cpu.as_slice(),
            cpu / 1_000_000,
        ),
        (
            "container_memory_usage_bytes",
            MetricType::Gauge,
            common.as_slice(),
            stats.memory.current,
        ),
        (
            "container_memory_working_set_bytes",
            MetricType::Gauge,
            common.as_slice(),
            working,
        ),
        (
            "container_spec_memory_limit_bytes",
            MetricType::Gauge,
            common.as_slice(),
            limit,
        ),
        (
            "container_threads",
            MetricType::Gauge,
            common.as_slice(),
            threads,
        ),
        (
            "container_threads_max",
            MetricType::Gauge,
            common.as_slice(),
            thread_limit,
        ),
    ] {
        let sample = samples.iter().find(|sample| sample.name == name);
        if !sample.is_some_and(|sample| {
            sample.metric_type() == kind
                && sample.timestamp == 0
                && sample.value.as_ref().map(|value| value.value) == Some(value)
                && sample
                    .label_values
                    .iter()
                    .map(String::as_str)
                    .eq(labels.iter().copied())
        }) {
            return Err(format!("unexpected cgroup metric {name}: {sample:?}").into());
        }
    }
    println!(
        "cri-stats: cgroup metrics and legacy ContainerStats ok \
         cpu_usec={cpu} memory_bytes={} working_set_bytes={working} memory_limit_bytes={limit} \
         threads={threads} threads_max={thread_limit}",
        stats.memory.current,
    );
    Ok(())
}
