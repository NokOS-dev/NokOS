//! CRI metrics schema and conversion helpers for observed kernel counters.

use nok_runtime::cgroup::io_metrics::IoDeviceStats;
use nok_runtime::cgroup::metrics::{Limit, MetricStats, PodMetricStats};

use crate::v1::{Metric, MetricDescriptor, MetricType, UInt64Value};

/// The attributes of a workload whose cgroup has already been verified.
#[derive(Debug, Clone, Copy)]
pub struct ContainerObservation<'a> {
    pub container: &'a str,
    pub id: &'a str,
    pub namespace: &'a str,
    pub pod: &'a str,
    pub started: Option<u64>,
    pub observed: u64,
    pub stats: &'a MetricStats,
}

/// Label values for a container whose identity has already been checked.
#[derive(Debug, Clone, Copy)]
pub struct ContainerLabels<'a> {
    pub container: &'a str,
    pub id: &'a str,
    pub namespace: &'a str,
    pub pod: &'a str,
}

impl<'a> ContainerObservation<'a> {
    fn labels(&self) -> ContainerLabels<'a> {
        ContainerLabels {
            container: self.container,
            id: self.id,
            namespace: self.namespace,
            pod: self.pod,
        }
    }
}

const COMMON: &[&str] = &["container", "id", "namespace", "pod"];
const CPU: &[&str] = &["container", "cpu", "id", "namespace", "pod"];
const DEVICE: &[&str] = &["container", "device", "id", "namespace", "pod"];
const BLOCK_IO: &[&str] = &[
    "container",
    "device",
    "id",
    "major",
    "minor",
    "namespace",
    "operation",
    "pod",
];
const INTERFACE: &[&str] = &["container", "id", "interface", "namespace", "pod"];
const PAGE_FAULT: &[&str] = &[
    "container",
    "failure_type",
    "id",
    "namespace",
    "pod",
    "scope",
];

#[derive(Clone, Copy)]
struct Spec {
    name: &'static str,
    help: &'static str,
    kind: MetricType,
    keys: &'static [&'static str],
}

impl Spec {
    const fn counter(name: &'static str, help: &'static str) -> Self {
        Self {
            name,
            help,
            kind: MetricType::Counter,
            keys: COMMON,
        }
    }

    const fn gauge(name: &'static str, help: &'static str) -> Self {
        Self {
            name,
            help,
            kind: MetricType::Gauge,
            keys: COMMON,
        }
    }

    const fn labels(mut self, keys: &'static [&'static str]) -> Self {
        self.keys = keys;
        self
    }

    fn metric(self, value: u64, labels: &[&str]) -> Metric {
        Metric {
            name: self.name.to_owned(),
            timestamp: 0,
            metric_type: self.kind as i32,
            label_values: labels.iter().map(|label| (*label).to_owned()).collect(),
            value: Some(UInt64Value { value }),
        }
    }

    fn descriptor(self) -> MetricDescriptor {
        MetricDescriptor {
            name: self.name.to_owned(),
            help: self.help.to_owned(),
            label_keys: self.keys.iter().map(|key| (*key).to_owned()).collect(),
        }
    }
}

type CgroupField = fn(&ContainerObservation<'_>) -> Option<u64>;

const fn seconds(usec: u64) -> u64 {
    usec / 1_000_000
}

const MEMORY_WORKING_SET: Spec = Spec::gauge(
    "container_memory_working_set_bytes",
    "Current memory usage minus inactive file cache, in bytes.",
);

const MEMORY_USAGE: Spec = Spec::gauge(
    "container_memory_usage_bytes",
    "Current cgroup memory usage in bytes.",
);

const CPU_USAGE: Spec = Spec::counter(
    "container_cpu_usage_seconds_total",
    "Cumulative CPU time across all cores in seconds.",
)
.labels(CPU);

// The same definition produces each descriptor and its values.
const OBSERVED: &[(Spec, CgroupField)] = &[
    (
        Spec::counter(
            "container_cpu_cfs_periods_total",
            "Elapsed CFS quota enforcement periods.",
        ),
        |s| s.stats.cpu.periods,
    ),
    (
        Spec::counter(
            "container_cpu_cfs_throttled_periods_total",
            "CFS periods in which the cgroup was throttled.",
        ),
        |s| s.stats.cpu.throttled_periods,
    ),
    (
        Spec::counter(
            "container_cpu_cfs_throttled_seconds_total",
            "Cumulative CFS throttling time in seconds.",
        ),
        |s| s.stats.cpu.throttled_usec.map(seconds),
    ),
    (
        Spec::counter(
            "container_cpu_system_seconds_total",
            "Cumulative system CPU time in seconds.",
        ),
        |s| s.stats.cpu.system_usec.map(seconds),
    ),
    (CPU_USAGE, |s| s.stats.cpu.usage_usec.map(seconds)),
    (
        Spec::counter(
            "container_cpu_user_seconds_total",
            "Cumulative user CPU time in seconds.",
        ),
        |s| s.stats.cpu.user_usec.map(seconds),
    ),
    (
        Spec::gauge(
            "container_last_seen",
            "Unix seconds when the workload was observed.",
        ),
        |s| Some(s.observed),
    ),
    (
        Spec::gauge(
            "container_memory_cache",
            "File-backed memory charged to the cgroup, in bytes.",
        ),
        |s| s.stats.memory.file,
    ),
    (
        Spec::counter(
            "container_memory_failcnt",
            "Cgroup v2 hard-limit events (memory.events max).",
        ),
        |s| s.stats.memory.limit_events,
    ),
    (
        Spec::gauge(
            "container_memory_kernel_usage",
            "Kernel memory charged to the cgroup, in bytes.",
        ),
        |s| s.stats.memory.kernel,
    ),
    (
        Spec::gauge(
            "container_memory_max_usage_bytes",
            "Peak cgroup memory usage in bytes.",
        ),
        |s| s.stats.memory.peak,
    ),
    (
        Spec::gauge(
            "container_memory_rss",
            "Anonymous memory charged to the cgroup, in bytes.",
        ),
        |s| s.stats.memory.anon,
    ),
    (MEMORY_USAGE, |s| Some(s.stats.memory.current)),
    (MEMORY_WORKING_SET, |s| s.stats.memory.working_set()),
    (
        Spec::counter(
            "container_oom_events_total",
            "Cgroup out-of-memory events, excluding separate counts of killed processes.",
        ),
        |s| s.stats.memory.oom_events,
    ),
    (
        Spec::gauge(
            "container_spec_memory_limit_bytes",
            "Configured finite cgroup memory limit in bytes.",
        ),
        |s| s.stats.memory.limit,
    ),
    (
        Spec::gauge(
            "container_start_time_seconds",
            "Unix seconds when the workload started.",
        ),
        |s| s.started,
    ),
    (
        Spec::gauge(
            "container_threads",
            "Current number of tasks in the cgroup and its descendants.",
        ),
        |s| Some(s.stats.pids.current),
    ),
    (
        Spec::gauge(
            "container_threads_max",
            "Configured cgroup task limit; zero denotes an unlimited limit.",
        ),
        |s| Some(s.stats.pids.limit.unwrap_or(0)),
    ),
    (
        Spec::gauge(
            "container_memory_mapped_file",
            "Bytes of mapped file-backed memory charged to the cgroup.",
        ),
        |s| s.stats.memory.mapped_file,
    ),
    (
        Spec::gauge(
            "container_memory_swap",
            "Bytes of swap in use by the cgroup.",
        ),
        |s| s.stats.memory.swap_current,
    ),
    (
        Spec::gauge(
            "container_spec_cpu_period",
            "Configured CFS period in microseconds.",
        ),
        |s| s.stats.cpu.period_usec,
    ),
    (
        Spec::gauge(
            "container_spec_cpu_shares",
            "Configured cgroup CPU weight expressed as v1 shares.",
        ),
        |s| s.stats.cpu.weight.and_then(cpu_shares),
    ),
    (
        Spec::gauge(
            "container_spec_memory_swap_limit_bytes",
            "Configured finite cgroup swap limit in bytes.",
        ),
        |s| match s.stats.memory.swap_limit {
            Some(Limit::Finite(limit)) => Some(limit),
            _ => None,
        },
    ),
];

const PAGE_FAULTS: Spec = Spec::counter(
    "container_memory_failures_total",
    "Cumulative page faults by kind and measurement scope.",
)
.labels(PAGE_FAULT);

const FILESYSTEM: [Spec; 4] = [
    Spec::gauge(
        "container_fs_inodes_free",
        "Free inodes in the writable layer's backing filesystem.",
    )
    .labels(DEVICE),
    Spec::gauge(
        "container_fs_inodes_total",
        "Total inodes in the writable layer's backing filesystem.",
    )
    .labels(DEVICE),
    Spec::gauge(
        "container_fs_limit_bytes",
        "Capacity in bytes of the writable layer's backing filesystem.",
    )
    .labels(DEVICE),
    Spec::gauge(
        "container_fs_usage_bytes",
        "Bytes allocated to the workload's writable snapshot.",
    )
    .labels(DEVICE),
];

const PROCESS: [Spec; 3] = [
    Spec::gauge(
        "container_processes",
        "Processes in the cgroup and its descendants.",
    ),
    Spec::gauge(
        "container_file_descriptors",
        "Open file descriptors held by processes in the cgroup.",
    ),
    Spec::gauge(
        "container_sockets",
        "Open socket file descriptors held by processes in the cgroup.",
    ),
];

const NETWORK: [Spec; 8] = [
    Spec::counter(
        "container_network_receive_bytes_total",
        "Bytes received by the sandbox interface.",
    )
    .labels(INTERFACE),
    Spec::counter(
        "container_network_receive_errors_total",
        "Receive errors recorded by the sandbox interface.",
    )
    .labels(INTERFACE),
    Spec::counter(
        "container_network_receive_packets_dropped_total",
        "Received packets dropped by the sandbox interface.",
    )
    .labels(INTERFACE),
    Spec::counter(
        "container_network_receive_packets_total",
        "Packets received by the sandbox interface.",
    )
    .labels(INTERFACE),
    Spec::counter(
        "container_network_transmit_bytes_total",
        "Bytes transmitted by the sandbox interface.",
    )
    .labels(INTERFACE),
    Spec::counter(
        "container_network_transmit_errors_total",
        "Transmit errors recorded by the sandbox interface.",
    )
    .labels(INTERFACE),
    Spec::counter(
        "container_network_transmit_packets_dropped_total",
        "Transmit packets dropped by the sandbox interface.",
    )
    .labels(INTERFACE),
    Spec::counter(
        "container_network_transmit_packets_total",
        "Packets transmitted by the sandbox interface.",
    )
    .labels(INTERFACE),
];

fn cpu_shares(weight: u64) -> Option<u64> {
    (1..=10_000)
        .contains(&weight)
        .then(|| 2 + (weight - 1) * 262_142 / 9_999)
}

const BLOCK_IO_USAGE: Spec = Spec::counter(
    "container_blkio_device_usage_total",
    "Cumulative cgroup block I/O bytes by device and operation.",
)
.labels(BLOCK_IO);

const IO_COUNTERS: [Spec; 4] = [
    Spec::counter(
        "container_fs_reads_bytes_total",
        "Cumulative bytes read from a block device by the cgroup.",
    )
    .labels(DEVICE),
    Spec::counter(
        "container_fs_reads_total",
        "Cumulative block read operations by the cgroup.",
    )
    .labels(DEVICE),
    Spec::counter(
        "container_fs_writes_bytes_total",
        "Cumulative bytes written to a block device by the cgroup.",
    )
    .labels(DEVICE),
    Spec::counter(
        "container_fs_writes_total",
        "Cumulative block write operations by the cgroup.",
    )
    .labels(DEVICE),
];

/// Fixed descriptor catalog for the runtime service.
pub fn descriptors() -> Vec<MetricDescriptor> {
    let mut descriptors: Vec<_> = OBSERVED
        .iter()
        .map(|(spec, _)| spec.descriptor())
        .chain(FILESYSTEM.iter().map(|spec| spec.descriptor()))
        .chain(NETWORK.iter().map(|spec| spec.descriptor()))
        .chain(PROCESS.iter().map(|spec| spec.descriptor()))
        .chain([PAGE_FAULTS.descriptor()])
        .chain([BLOCK_IO_USAGE.descriptor()])
        .chain(IO_COUNTERS.iter().map(|spec| spec.descriptor()))
        .collect();
    descriptors.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    descriptors
}

/// Converts real observations from the existing controllers. Missing keyed
/// counters produce no sample; counters observed as zero are included.
pub fn cgroup_samples(sample: &ContainerObservation<'_>) -> Vec<Metric> {
    let labels = sample.labels();
    let common = [labels.container, labels.id, labels.namespace, labels.pod];
    let by_cpu = [
        labels.container,
        "total",
        labels.id,
        labels.namespace,
        labels.pod,
    ];
    let counters = OBSERVED.iter().filter_map(|(spec, value)| {
        let values = if spec.keys == CPU {
            by_cpu.as_slice()
        } else {
            common.as_slice()
        };
        Some(spec.metric(value(sample)?, values))
    });

    let faults = [
        ("pgfault", sample.stats.memory.page_faults),
        ("pgmajfault", sample.stats.memory.major_faults),
    ]
    .into_iter()
    .filter_map(|(kind, value)| {
        let values = [
            labels.container,
            kind,
            labels.id,
            labels.namespace,
            labels.pod,
            "hierarchy",
        ];
        Some(PAGE_FAULTS.metric(value?, &values))
    });
    counters.chain(faults).collect()
}

/// Converts only the counters with dedicated Pod cgroup attribution.
pub(crate) fn pod_cgroup_samples(pod: PodLabels<'_>, stats: PodMetricStats) -> [Metric; 3] {
    let common = ["", pod.id, pod.namespace, pod.pod];
    let cpu = ["", "total", pod.id, pod.namespace, pod.pod];
    [
        CPU_USAGE.metric(seconds(stats.cpu_usage_usec), &cpu),
        MEMORY_USAGE.metric(stats.memory_current, &common),
        MEMORY_WORKING_SET.metric(stats.memory_working_set, &common),
    ]
}

/// Backing filesystem capacity and allocated usage are separate gauges.
#[cfg(target_os = "linux")]
pub fn filesystem_samples(
    labels: ContainerLabels<'_>,
    sample: &nok_image::snapshot::UpperMetrics,
) -> Vec<Metric> {
    let device = format!("{}:{}", sample.device_major, sample.device_minor);
    let values = [
        labels.container,
        device.as_str(),
        labels.id,
        labels.namespace,
        labels.pod,
    ];
    FILESYSTEM
        .iter()
        .zip([
            sample.backing_free_inodes,
            sample.backing_inodes,
            sample.backing_bytes,
            sample.allocated_bytes,
        ])
        .map(|(spec, value)| spec.metric(value, &values))
        .collect()
}

/// Converts the observed device counters for a verified container cgroup.
pub fn io_samples(identity: ContainerLabels<'_>, devices: &[IoDeviceStats]) -> Vec<Metric> {
    let mut samples = Vec::new();
    for stats in devices {
        let device = format!("{}:{}", stats.major, stats.minor);
        let major = stats.major.to_string();
        let minor = stats.minor.to_string();
        for (operation, counter) in [("Read", stats.rbytes), ("Write", stats.wbytes)] {
            if let Some(counter) = counter {
                samples.push(BLOCK_IO_USAGE.metric(
                    counter,
                    &[
                        identity.container,
                        &device,
                        identity.id,
                        &major,
                        &minor,
                        identity.namespace,
                        operation,
                        identity.pod,
                    ],
                ));
            }
        }
        let labels = [
            identity.container,
            &device,
            identity.id,
            identity.namespace,
            identity.pod,
        ];
        samples.extend(
            IO_COUNTERS
                .iter()
                .zip([stats.rbytes, stats.rios, stats.wbytes, stats.wios])
                .filter_map(|(spec, value)| value.map(|counter| spec.metric(counter, &labels))),
        );
    }
    samples
}

/// Converts process counts for a verified, live container cgroup.
pub fn process_samples(
    identity: ContainerLabels<'_>,
    sample: &nok_runtime::process_metrics::ProcessMetrics,
) -> [Metric; 3] {
    let labels = [
        identity.container,
        identity.id,
        identity.namespace,
        identity.pod,
    ];
    let values = [sample.processes, sample.file_descriptors, sample.sockets];
    std::array::from_fn(|index| PROCESS[index].metric(values[index], &labels))
}

/// Identity of a verified non-host network sandbox.
#[derive(Debug, Clone, Copy)]
pub struct PodLabels<'a> {
    pub id: &'a str,
    pub namespace: &'a str,
    pub pod: &'a str,
}

/// A single direction's observed interface counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterfaceCounters {
    pub bytes: u64,
    pub errors: u64,
    pub dropped: u64,
    pub packets: u64,
}

/// Converts counters from one interface of a Pod's own network namespace.
pub fn network_samples(
    pod: PodLabels<'_>,
    interface: &str,
    receive: InterfaceCounters,
    transmit: InterfaceCounters,
) -> [Metric; 8] {
    let labels = ["", pod.id, interface, pod.namespace, pod.pod];
    let values = [
        receive.bytes,
        receive.errors,
        receive.dropped,
        receive.packets,
        transmit.bytes,
        transmit.errors,
        transmit.dropped,
        transmit.packets,
    ];
    std::array::from_fn(|index| NETWORK[index].metric(values[index], &labels))
}

#[cfg(test)]
mod tests {
    use nok_runtime::cgroup::metrics::{CpuMetrics, MemoryMetrics};

    use super::*;

    #[test]
    fn planned_catalog_has_unique_sorted_names_and_labels() {
        let descriptors = descriptors();
        assert_eq!(descriptors.len(), 45);
        assert!(
            descriptors
                .windows(2)
                .all(|pair| pair[0].name < pair[1].name)
        );
        for spec in descriptors {
            assert!(!spec.help.is_empty());
            assert!(!spec.label_keys.is_empty());
            assert!(spec.label_keys.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }

    #[test]
    fn io_samples_preserve_observed_zero_and_omit_missing_counters() {
        let identity = ContainerLabels {
            container: "worker",
            id: "cgroup",
            namespace: "default",
            pod: "web",
        };
        let samples = io_samples(
            identity,
            &[IoDeviceStats {
                major: 253,
                minor: 1,
                rbytes: Some(0),
                wbytes: Some(65_536),
                rios: None,
                wios: Some(2),
            }],
        );
        let expected = [
            ("container_blkio_device_usage_total", 0),
            ("container_blkio_device_usage_total", 65_536),
            ("container_fs_reads_bytes_total", 0),
            ("container_fs_writes_bytes_total", 65_536),
            ("container_fs_writes_total", 2),
        ];
        assert_eq!(samples.len(), expected.len());
        for (sample, (name, value)) in samples.iter().zip(expected) {
            assert_eq!(sample.name, name);
            assert_eq!(sample.value, Some(UInt64Value { value }));
            assert_eq!(sample.metric_type, MetricType::Counter as i32);
            assert_eq!(sample.timestamp, 0);
        }
        assert_eq!(
            samples[0].label_values,
            [
                "worker", "253:1", "cgroup", "253", "1", "default", "Read", "web"
            ],
        );
        assert_eq!(samples[1].label_values[6], "Write");
        assert_eq!(
            samples[2].label_values,
            ["worker", "253:1", "cgroup", "default", "web"],
        );
        assert!(io_samples(identity, &[]).is_empty());
    }

    #[test]
    fn network_samples_are_pod_scoped_and_keep_zero() {
        let samples = network_samples(
            PodLabels {
                id: "sandbox-id",
                namespace: "default",
                pod: "web",
            },
            "eth0",
            InterfaceCounters {
                bytes: 64,
                errors: 0,
                dropped: 0,
                packets: 1,
            },
            InterfaceCounters {
                bytes: 128,
                errors: 0,
                dropped: 0,
                packets: 2,
            },
        );
        assert_eq!(
            samples[0].label_values,
            ["", "sandbox-id", "eth0", "default", "web"]
        );
        assert_eq!(samples[0].name, "container_network_receive_bytes_total");
        assert_eq!(samples[0].value.unwrap().value, 64);
        assert_eq!(samples[1].value.unwrap().value, 0);
        assert_eq!(samples[7].name, "container_network_transmit_packets_total");
        assert_eq!(samples[7].value.unwrap().value, 2);
        assert!(
            samples
                .iter()
                .all(|sample| sample.metric_type() == MetricType::Counter)
        );
    }

    #[test]
    fn cgroup_controls_and_fault_samples_use_actual_values() {
        let stats = MetricStats {
            cpu: CpuMetrics {
                period_usec: Some(100_000),
                weight: Some(1),
                ..Default::default()
            },
            memory: MemoryMetrics {
                swap_current: Some(0),
                swap_limit: Some(Limit::Finite(0)),
                page_faults: Some(20),
                major_faults: Some(2),
                ..Default::default()
            },
            ..Default::default()
        };
        let observation = ContainerObservation {
            container: "server",
            id: "c01",
            namespace: "default",
            pod: "backend",
            started: None,
            observed: 100,
            stats: &stats,
        };
        let samples = cgroup_samples(&observation);
        let value = |name| {
            samples
                .iter()
                .find(|sample| sample.name == name)
                .and_then(|sample| sample.value)
                .map(|value| value.value)
        };
        assert_eq!(value("container_spec_cpu_period"), Some(100_000));
        assert_eq!(value("container_spec_cpu_shares"), Some(2));
        assert_eq!(value("container_memory_swap"), Some(0));
        assert_eq!(value("container_spec_memory_swap_limit_bytes"), Some(0));
        assert_eq!(cpu_shares(10_000), Some(262_144));
        assert_eq!(cpu_shares(0), None);
        let faults: Vec<_> = samples
            .iter()
            .filter(|sample| sample.name == "container_memory_failures_total")
            .collect();
        assert_eq!(faults.len(), 2);
        assert_eq!(
            faults[0].label_values,
            [
                "server",
                "pgfault",
                "c01",
                "default",
                "backend",
                "hierarchy"
            ]
        );
        assert_eq!(faults[0].value.unwrap().value, 20);
        assert_eq!(faults[1].label_values[1], "pgmajfault");
        assert_eq!(faults[1].value.unwrap().value, 2);
    }

    #[test]
    fn cgroup_samples_use_live_values_and_descriptor_order() {
        let stats = MetricStats {
            cpu: CpuMetrics {
                usage_usec: Some(2_999_999),
                user_usec: Some(15),
                ..Default::default()
            },
            memory: MemoryMetrics {
                current: 1000,
                inactive_file: Some(200),
                oom_events: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let sample = ContainerObservation {
            container: "server",
            id: "c01",
            namespace: "default",
            pod: "backend",
            started: Some(80),
            observed: 100,
            stats: &stats,
        };
        let samples = cgroup_samples(&sample);
        let find = |name| samples.iter().find(|metric| metric.name == name);
        let value = |name| find(name).and_then(|metric| metric.value).map(|v| v.value);
        let cpu = find("container_cpu_usage_seconds_total").unwrap();
        assert_eq!(
            cpu.label_values,
            ["server", "total", "c01", "default", "backend"]
        );
        assert_eq!(cpu.metric_type(), MetricType::Counter);
        assert_eq!(cpu.timestamp, 0);
        assert_eq!(value("container_cpu_usage_seconds_total"), Some(2));
        assert_eq!(value("container_cpu_user_seconds_total"), Some(0));
        assert_eq!(value("container_cpu_system_seconds_total"), None);
        assert_eq!(value("container_memory_working_set_bytes"), Some(800));
        assert_eq!(value("container_memory_failcnt"), None);
        assert_eq!(value("container_oom_events_total"), Some(0));
        assert_eq!(value("container_threads_max"), Some(0));
        assert_eq!(value("container_start_time_seconds"), Some(80));
        assert_eq!(value("container_last_seen"), Some(100));
        assert_eq!(value("container_memory_swap"), None);
        let descriptors = descriptors();
        for metric in &samples {
            let spec = descriptors
                .iter()
                .find(|spec| spec.name == metric.name)
                .unwrap();
            assert_eq!(spec.label_keys.len(), metric.label_values.len());
        }
    }
}
