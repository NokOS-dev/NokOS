//! Select and recheck the sandbox behind Pod-scoped samples.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use tonic::Status;

use super::{Mode, Pods, Record, SandboxState, blocking};
use crate::metrics::{PodLabels, pod_cgroup_samples};
use crate::v1::Metric;

pub(super) type NetworkProvider =
    dyn Fn(&Record) -> Result<Option<Vec<Metric>>, String> + Send + Sync;

impl Pods {
    /// Installs the daemon's read-only private network provider.
    pub fn with_network_metrics(
        mut self,
        provider: impl Fn(&Record) -> Result<Option<Vec<Metric>>, String> + Send + Sync + 'static,
    ) -> Self {
        self.network_metrics = Some(Arc::new(provider));
        self
    }

    pub(crate) fn metrics_targets(&self, limit: usize) -> Result<Vec<Record>, Status> {
        let records = self.records();
        let targets: Vec<_> = records
            .values()
            .filter(|record| record.state == SandboxState::Ready)
            .take(limit + 1)
            .cloned()
            .collect();
        if targets.len() > limit {
            return Err(Status::resource_exhausted(
                "too many sandboxes to collect metrics",
            ));
        }
        Ok(targets)
    }

    pub(crate) fn metrics_target_current(&self, record: &Record) -> bool {
        self.records().get(&record.id) == Some(record)
    }

    pub(crate) async fn pod_metrics(&self, record: &Record) -> Result<Vec<Metric>, Status> {
        let collect_cgroup = dedicated_parent(record, &self.records());
        let backend = Arc::clone(&self.backend);
        let network = self.network_metrics.clone();
        let target = record.clone();
        let (mut metrics, cgroup) = blocking(move || {
            let mut metrics = Vec::new();
            if target.network == Mode::Pod
                && let Some(provider) = network
                && let Some(samples) = provider(&target)?
            {
                metrics = samples;
            }
            let cgroup = if collect_cgroup {
                backend.metric_stats(&target.cgroup_parent)?
            } else {
                None
            };
            Ok((metrics, cgroup))
        })
        .await?;
        if let Some(stats) = cgroup
            && dedicated_parent(record, &self.records())
        {
            metrics.extend(pod_cgroup_samples(
                PodLabels {
                    id: &record.id,
                    namespace: &record.namespace,
                    pod: &record.name,
                },
                stats,
            ));
        }
        Ok(metrics)
    }
}

pub(super) fn dedicated_parent(record: &Record, records: &BTreeMap<String, Record>) -> bool {
    let parent = Path::new(&record.cgroup_parent);
    // The supported kubelet uses cgroupfs. Its Pod directory includes the
    // Pod UID, below the kubepods hierarchy, including its QoS subtree.
    !record.uid.is_empty()
        && super::super::convert::valid_cgroup_parent(&record.cgroup_parent)
        && parent.starts_with("/kubepods")
        && parent
            .file_name()
            .is_some_and(|name| name == format!("pod{}", record.uid).as_str())
        && records.get(&record.id) == Some(record)
        && !records.values().any(|other| {
            other.id != record.id
                && !other.cgroup_parent.is_empty()
                && Path::new(&other.cgroup_parent).starts_with(parent)
        })
}

#[cfg(target_os = "linux")]
pub(super) fn read_cgroup(
    parent: &str,
) -> std::io::Result<nok_runtime::cgroup::metrics::PodMetricStats> {
    use std::io;
    use std::os::fd::AsFd;

    use rustix::fs::{FsWord, Mode, OFlags, ResolveFlags, fstat, fstatfs, open, openat2};

    const CGROUP2_MAGIC: FsWord = 0x6367_7270;

    let root = open(
        nok_runtime::CGROUP_ROOT,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if fstatfs(&root)?.f_type != CGROUP2_MAGIC {
        return Err(io::Error::other("expected cgroup v2 for Pod metrics"));
    }
    let open_parent = || {
        openat2(
            &root,
            parent.trim_start_matches('/'),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )
    };
    let group = open_parent()?;
    let before = fstat(&group)?;
    let metrics = nok_runtime::cgroup::metrics::read_pod_metric_stats(group.as_fd())?;
    let after = fstat(open_parent()?)?;
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino) {
        return Err(io::Error::other(
            "Pod cgroup changed during metrics collection",
        ));
    }
    Ok(metrics)
}
