//! Check the internal metrics conversion on the same live cgroup as ContainerStats.

use std::os::fd::AsFd;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use nok_cri::metrics::{
    ContainerLabels, ContainerObservation, cgroup_samples, filesystem_samples, process_samples,
};
use nok_cri::v1::{
    ContainerStats, ExecSyncRequest, ExecSyncResponse, MetricType, PodSandboxConfig,
};
use nok_image::snapshot::{Overlay, ROOT};
use nok_runtime::cgroup::{Stats, metrics::read_metric_stats, read_stats};
use nok_runtime::process_metrics::read_process_metrics;
use rustix::fs::{Mode, OFlags, open};
use tonic::client::Grpc;
use tonic::transport::Channel;

use super::linux::{POLL, Result, rpc};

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

    let io_listed = |path: &Path| {
        std::fs::read_to_string(path)
            .ok()
            .map(|text| text.split_ascii_whitespace().any(|name| name == "io"))
    };
    let parent = cgroup.parent().ok_or("missing fixture cgroup parent")?;
    println!(
        "cri-stats: I/O controller root_available={:?} parent_enabled={:?}",
        io_listed(Path::new("/sys/fs/cgroup/cgroup.controllers")),
        io_listed(&parent.join("cgroup.subtree_control")),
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

    let identity = labels(legacy, sandbox)?;
    let observed = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let samples = cgroup_samples(&ContainerObservation {
        container: identity.container,
        id: identity.id,
        namespace: identity.namespace,
        pod: identity.pod,
        started: None,
        observed,
        stats: &stats,
    });

    let common = [
        identity.container,
        identity.id,
        identity.namespace,
        identity.pod,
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
    let value = |name| {
        samples
            .iter()
            .find(|metric| metric.name == name)
            .and_then(|metric| metric.value)
            .map(|value| value.value)
    };
    if value("container_memory_swap") != Some(0)
        || value("container_spec_memory_swap_limit_bytes") != Some(0)
        || value("container_spec_cpu_period") != Some(100_000)
        || value("container_spec_cpu_shares").is_none()
    {
        return Err(format!("unexpected swap or CPU control metrics: {stats:?}").into());
    }
    println!("cri-stats: live swap and CPU control metrics ok");

    println!(
        "cri-stats: cgroup metrics and legacy ContainerStats ok \
         cpu_usec={cpu} memory_bytes={} working_set_bytes={working} memory_limit_bytes={limit} \
         threads={threads} threads_max={thread_limit}",
        stats.memory.current,
    );
    Ok(())
}

pub(super) fn labels<'a>(
    legacy: &'a ContainerStats,
    sandbox: &'a PodSandboxConfig,
) -> Result<ContainerLabels<'a>> {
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
    Ok(ContainerLabels {
        container,
        id: &attributes.id,
        namespace: &pod.namespace,
        pod: &pod.name,
    })
}

pub(super) async fn check_filesystem(
    client: &mut Grpc<Channel>,
    legacy: &ContainerStats,
    sandbox: &PodSandboxConfig,
) -> Result<()> {
    let identity = labels(legacy, sandbox)?;
    let overlay = Overlay::new(ROOT);
    let before = overlay.upper_metrics(identity.id)?;
    filesystem_command(client, identity.id, "metrics-write").await?;
    let written = overlay.upper_metrics(identity.id);
    filesystem_command(client, identity.id, "metrics-unlink").await?;
    let written = written?;
    let deleted = overlay.upper_metrics(identity.id)?;
    if written.allocated_bytes <= before.allocated_bytes
        || written.allocated_bytes <= deleted.allocated_bytes
        || written.backing_bytes < written.allocated_bytes
        || written.backing_inodes < written.backing_free_inodes
    {
        return Err(format!(
            "unexpected upper usage: before {before:?}, written {written:?}, deleted {deleted:?}"
        )
        .into());
    }
    let expected = [
        ("container_fs_inodes_free", written.backing_free_inodes),
        ("container_fs_inodes_total", written.backing_inodes),
        ("container_fs_limit_bytes", written.backing_bytes),
        ("container_fs_usage_bytes", written.allocated_bytes),
    ];
    let device = format!("{}:{}", written.device_major, written.device_minor);
    let expected_labels = [
        identity.container,
        &device,
        identity.id,
        identity.namespace,
        identity.pod,
    ];
    let metrics = filesystem_samples(identity, &written);
    for (name, value) in expected {
        let sample = metrics.iter().find(|metric| metric.name == name);
        if !sample.is_some_and(|metric| {
            metric.metric_type() == MetricType::Gauge
                && metric.timestamp == 0
                && metric.value.is_some_and(|v| v.value == value)
                && metric
                    .label_values
                    .iter()
                    .map(String::as_str)
                    .eq(expected_labels)
        }) {
            return Err(format!("unexpected filesystem metric {name}: {sample:?}").into());
        }
    }
    println!(
        "cri-stats: upper metrics write and delete ok before={} written={} deleted={}",
        before.allocated_bytes, written.allocated_bytes, deleted.allocated_bytes
    );
    Ok(())
}

async fn filesystem_command(client: &mut Grpc<Channel>, id: &str, mode: &str) -> Result<()> {
    let response: ExecSyncResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/ExecSync",
        ExecSyncRequest {
            container_id: id.to_owned(),
            cmd: vec![
                "/bin/check".to_owned(),
                "payload".to_owned(),
                mode.to_owned(),
            ],
            timeout: 5,
        },
    )
    .await?;
    if response.exit_code != 0 {
        return Err(format!("{mode}: {:?}", String::from_utf8_lossy(&response.stderr)).into());
    }
    Ok(())
}

pub(super) async fn check_processes(
    cgroup: &Path,
    legacy: &ContainerStats,
    sandbox: &PodSandboxConfig,
) -> Result<()> {
    let cgroup_root = Path::new("/sys/fs/cgroup");
    let membership = Path::new("/").join(cgroup.strip_prefix(cgroup_root)?);
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let root = open(cgroup_root, flags, Mode::empty())?;
    let group = open(cgroup, flags, Mode::empty())?;
    let procfs = open("/proc", flags, Mode::empty())?;

    // StartContainer returns before the workload has bound its loopback socket.
    let counts = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let counts =
                read_process_metrics(group.as_fd(), root.as_fd(), procfs.as_fd(), &membership)?;
            if counts.sockets > 0 {
                return Ok::<_, std::io::Error>(counts);
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await??;
    if counts.processes != 1 || counts.file_descriptors <= counts.sockets {
        return Err(format!("unexpected workload process metrics {counts:?}").into());
    }

    let identity = labels(legacy, sandbox)?;
    let samples = process_samples(identity, &counts);
    for (metric, (name, value)) in samples.iter().zip([
        ("container_processes", counts.processes),
        ("container_file_descriptors", counts.file_descriptors),
        ("container_sockets", counts.sockets),
    ]) {
        if metric.name != name || metric.value.map(|value| value.value) != Some(value) {
            return Err(format!("unexpected process metric {metric:?}").into());
        }
    }
    println!(
        "cri-stats: process and FD metrics ok processes={} descriptors={} socket_fds={}",
        counts.processes, counts.file_descriptors, counts.sockets
    );
    Ok(())
}

pub(super) fn check_network() -> Result<()> {
    let status = std::process::Command::new("/usr/bin/pod-network-metrics-check").status()?;
    if !status.success() {
        return Err(format!("Pod network metrics check exited with {status}").into());
    }
    Ok(())
}
