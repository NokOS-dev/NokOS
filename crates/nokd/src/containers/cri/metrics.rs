//! Read-only metrics for one live CRI container generation.

use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use nok_common::proc_stat;
use nok_cri::metrics::{self, ContainerLabels, ContainerObservation};
use nok_cri::v1::Metric;
use nok_image::snapshot;
use nok_runtime::cgroup::io_metrics::read_io_metrics;
use nok_runtime::cgroup::metrics::{MetricStats, read_metric_stats};
use nok_runtime::cgroup::parse;
use nok_runtime::process_metrics::{ProcessMetrics, read_process_metrics_until};
use nok_runtime::{CGROUP_ROOT, Status};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{
    CWD, FsWord, Mode, OFlags, PROC_SUPER_MAGIC, ResolveFlags, fstat, fstatfs, openat2,
};
use rustix::process::Pid;

use super::{Node, lock};

const CGROUP2_MAGIC: FsWord = 0x6367_7270;
const MAX_OBSERVATION_BYTES: u64 = 8 * 1024;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
const BELOW: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

struct Generation {
    pid: Pid,
    start_ticks: u64,
    started: Option<u64>,
    pidfd: OwnedFd,
    cgroup: PathBuf,
}

impl Generation {
    fn capture(node: &Node, id: &str) -> io::Result<Option<Self>> {
        let table = lock(&node.table);
        let Some(entry) = table.get(id).filter(|entry| entry.cri) else {
            return Ok(None);
        };
        let container = &entry.container;
        let state = container.state();
        if state.status != Status::Running {
            return Ok(None);
        }
        // Only duplicate kernel handles and copy the in-memory generation
        // under the table lock. All filesystem lookups and polling are later.
        let pidfd = container
            .pidfd()
            .ok_or_else(|| invalid("running container has no pidfd"))?
            .try_clone_to_owned()?;
        Ok(Some(Self {
            pid: container.pid(),
            start_ticks: container.start_time(),
            started: state.started,
            pidfd,
            cgroup: container.cgroup().to_owned(),
        }))
    }

    fn still_running(&self, node: &Node, id: &str) -> io::Result<bool> {
        {
            let table = lock(&node.table);
            let Some(entry) = table.get(id).filter(|entry| entry.cri) else {
                return Ok(false);
            };
            let c = &entry.container;
            let state = c.state();
            if c.pid() != self.pid
                || c.start_time() != self.start_ticks
                || state.status != Status::Running
            {
                return Ok(false);
            }
            if c.cgroup() != self.cgroup || state.started != self.started {
                return Err(invalid(
                    "live container metadata changed during metrics collection",
                ));
            }
        }
        Ok(!self.exited()?)
    }

    fn exited(&self) -> io::Result<bool> {
        let mut fd = [PollFd::new(&self.pidfd, PollFlags::IN)];
        poll(&mut fd, Some(&Timespec::default()))?;
        let events = fd[0].revents();
        if events.intersects(PollFlags::ERR | PollFlags::NVAL) {
            return Err(io::Error::other("container metrics pidfd poll failed"));
        }
        Ok(events.intersects(PollFlags::IN | PollFlags::HUP))
    }

    fn sample(
        &self,
        labels: ContainerLabels<'_>,
        paths: &Paths<'_>,
        pinned: &Directories,
        deadline: Instant,
    ) -> io::Result<Option<Vec<Metric>>> {
        let started = self
            .started
            .filter(|started| *started != 0)
            .ok_or_else(|| invalid("running container has no Unix start time"))?;
        measure(deadline, "verify container init", || {
            self.verify_process(pinned.init.as_fd(), &paths.membership)
        })?;

        let stats = measure(deadline, "cgroup metrics", || {
            let stats = read_metric_stats(pinned.cgroup.as_fd())?;
            required_cgroup_fields(&stats)?;
            Ok(stats)
        })?;
        let processes = measure(deadline, "process metrics", || {
            read_process_metrics_until(
                pinned.cgroup.as_fd(),
                pinned.cgroup_root.as_fd(),
                pinned.procfs.as_fd(),
                &paths.membership,
                deadline,
            )
        });
        let Some(processes) = process_observation(processes, || {
            measure(deadline, "revalidate empty process observation", || {
                let events = read_pinned_file(pinned.cgroup.as_fd(), c"cgroup.events")?;
                let populated = cgroup_populated(&events)?;
                if !populated {
                    // An exiting init may still have a proc entry and an
                    // unreadable pidfd. Keep attribution to the original
                    // directories and rule out a move out of this cgroup.
                    pinned.verify(paths)?;
                    self.verify_process(pinned.init.as_fd(), &paths.membership)?;
                }
                Ok(populated)
            })
        })?
        else {
            tracing::debug!(
                container_id = labels.id,
                populated = 0,
                "omitting metrics for an unpopulated container cgroup"
            );
            return Ok(None);
        };
        let upper = measure(deadline, "snapshot upper metrics", || {
            snapshot::read_upper_metrics(pinned.upper.as_fd(), deadline)
        })?;
        let devices = measure(deadline, "block I/O metrics", || {
            read_io_metrics(pinned.cgroup.as_fd())
        })?;

        measure(deadline, "revalidate container metrics objects", || {
            pinned.verify(paths)?;
            self.verify_process(pinned.init.as_fd(), &paths.membership)
        })?;
        let observed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        let mut samples = metrics::cgroup_samples(&ContainerObservation {
            container: labels.container,
            id: labels.id,
            namespace: labels.namespace,
            pod: labels.pod,
            started: Some(started),
            observed,
            stats: &stats,
        });
        samples.extend(metrics::process_samples(labels, &processes));
        samples.extend(metrics::filesystem_samples(labels, &upper));
        if let Some(devices) = devices {
            samples.extend(metrics::io_samples(labels, &devices));
        }
        Ok(Some(samples))
    }

    fn verify_process(&self, init: BorrowedFd<'_>, membership: &Path) -> io::Result<()> {
        let stat = read_pinned_file(init, c"stat")?;
        if proc_stat::start_time(&stat) != Some(self.start_ticks) {
            return Err(invalid("container init start ticks changed"));
        }
        let groups = read_pinned_file(init, c"cgroup")?;
        let actual = groups
            .strip_prefix(b"0::")
            .and_then(|path| path.strip_suffix(b"\n"));
        if actual != Some(membership.as_os_str().as_bytes()) {
            return Err(invalid("container init cgroup membership changed"));
        }
        Ok(())
    }
}

struct Paths<'a> {
    cgroup: &'a Path,
    membership: PathBuf,
    upper: PathBuf,
}

impl<'a> Paths<'a> {
    fn new(cgroup: &'a Path, id: &str) -> io::Result<Self> {
        let cgroup = cgroup
            .strip_prefix(CGROUP_ROOT)
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or_else(|| invalid("container cgroup is outside the runtime hierarchy"))?;
        let id = Path::new(id);
        if id.file_name() != Some(id.as_os_str()) {
            return Err(invalid("invalid container snapshot ID"));
        }
        Ok(Self {
            cgroup,
            membership: Path::new("/").join(cgroup),
            upper: id.join("upper"),
        })
    }
}

struct Directories {
    procfs: OwnedFd,
    init: OwnedFd,
    cgroup_root: OwnedFd,
    cgroup: OwnedFd,
    snapshots: OwnedFd,
    upper: OwnedFd,
}

impl Directories {
    fn open(paths: &Paths<'_>, pid: Pid) -> io::Result<Self> {
        let procfs = trusted_root("/proc")?;
        let cgroup_root = trusted_root(CGROUP_ROOT)?;
        if fstatfs(&procfs)?.f_type != PROC_SUPER_MAGIC
            || fstatfs(&cgroup_root)?.f_type != CGROUP2_MAGIC
        {
            return Err(invalid("expected host procfs and cgroup v2"));
        }
        let snapshots = trusted_root(snapshot::ROOT)?;
        let init = below(&procfs, Path::new(&pid.as_raw_nonzero().get().to_string()))?;
        let cgroup = below(&cgroup_root, paths.cgroup)?;
        let upper = below(&snapshots, &paths.upper)?;
        Ok(Self {
            procfs,
            init,
            cgroup_root,
            cgroup,
            snapshots,
            upper,
        })
    }

    fn verify(&self, paths: &Paths<'_>) -> io::Result<()> {
        if identity(&self.cgroup)? != identity(&below(&self.cgroup_root, paths.cgroup)?)? {
            return Err(invalid("container cgroup directory changed"));
        }
        if identity(&self.upper)? != identity(&below(&self.snapshots, &paths.upper)?)? {
            return Err(invalid("container snapshot upper changed"));
        }
        Ok(())
    }
}

fn trusted_root(path: &str) -> io::Result<OwnedFd> {
    Ok(openat2(
        CWD,
        path,
        DIRECTORY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?)
}

fn below(root: &OwnedFd, path: &Path) -> io::Result<OwnedFd> {
    Ok(openat2(root, path, DIRECTORY, Mode::empty(), BELOW)?)
}

fn identity(fd: &OwnedFd) -> io::Result<(u64, u64)> {
    let stat = fstat(fd)?;
    Ok((stat.st_dev, stat.st_ino))
}

fn read_pinned_file(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<Vec<u8>> {
    let fd = openat2(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
        BELOW,
    )?;
    let mut data = Vec::new();
    File::from(fd)
        .take(MAX_OBSERVATION_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_OBSERVATION_BYTES {
        return Err(invalid(format!("{name:?} exceeded observation byte limit")));
    }
    Ok(data)
}

fn cgroup_populated(events: &[u8]) -> io::Result<bool> {
    let mut populated = parse::keyed(events)
        .map_err(|error| invalid(format!("cgroup.events: {error}")))?
        .into_iter()
        .filter_map(|(key, value)| (key == "populated").then_some(value));
    match (populated.next(), populated.next()) {
        (Some(0), None) => Ok(false),
        (Some(1), None) => Ok(true),
        _ => Err(invalid("cgroup.events: expected one populated 0 or 1")),
    }
}

fn process_observation(
    observation: io::Result<ProcessMetrics>,
    populated: impl FnOnce() -> io::Result<bool>,
) -> io::Result<Option<ProcessMetrics>> {
    let counts = observation?;
    if counts.processes == 0 && !populated()? {
        return Ok(None);
    }
    Ok(Some(counts))
}

fn required_cgroup_fields(stats: &MetricStats) -> io::Result<()> {
    let cpu = &stats.cpu;
    let memory = &stats.memory;
    for (key, value) in [
        ("cpu.stat usage_usec", cpu.usage_usec),
        ("cpu.stat user_usec", cpu.user_usec),
        ("cpu.stat system_usec", cpu.system_usec),
        ("cpu.stat nr_periods", cpu.periods),
        ("cpu.stat nr_throttled", cpu.throttled_periods),
        ("cpu.stat throttled_usec", cpu.throttled_usec),
        ("cpu.max period", cpu.period_usec),
        ("cpu.weight", cpu.weight),
        ("memory.stat file", memory.file),
        ("memory.stat anon", memory.anon),
        ("memory.stat kernel", memory.kernel),
        ("memory.stat inactive_file", memory.inactive_file),
        ("memory.stat file_mapped", memory.mapped_file),
        ("memory.stat pgfault", memory.page_faults),
        ("memory.stat pgmajfault", memory.major_faults),
        ("memory.events max", memory.limit_events),
        ("memory.events oom", memory.oom_events),
    ] {
        if value.is_none() {
            return Err(invalid(format!("missing {key}")));
        }
    }
    // Peak and swap files are capability-dependent. The converter separately
    // omits unlimited memory and swap limits.
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn check_deadline(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "container metrics deadline exceeded",
        ));
    }
    Ok(())
}

fn measure<T>(
    deadline: Instant,
    stage: &str,
    read: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    check_deadline(deadline)?;
    read().map_err(|error| io::Error::new(error.kind(), format!("{stage}: {error}")))
}

pub(super) fn collect(
    node: &Node,
    labels: ContainerLabels<'_>,
    deadline: Instant,
) -> Result<Option<Vec<Metric>>, tonic::Status> {
    let id = labels.id;
    let read = || {
        check_deadline(deadline)?;
        let Some(target) = Generation::capture(node, id)? else {
            return Ok(None);
        };
        if target.exited()? {
            return Ok(None);
        }
        let observation = (|| -> io::Result<_> {
            let paths = Paths::new(&target.cgroup, id)?;
            let pinned = measure(deadline, "pin metrics directories", || {
                Directories::open(&paths, target.pid)
            })?;
            let result = target.sample(labels, &paths, &pinned, deadline);
            Ok((pinned, result))
        })();
        // Keep the kernel objects pinned through the table recheck. Discard a
        // read failure only when the sampled generation has actually ended.
        if !target.still_running(node, id)? {
            check_deadline(deadline)?;
            return Ok(None);
        }
        let (_pinned, result) = observation?;
        let metrics = result?;
        check_deadline(deadline)?;
        Ok(metrics)
    };
    read().map_err(|error: io::Error| {
        let message = format!("container {id} metrics: {error}");
        if error.kind() == io::ErrorKind::TimedOut {
            tonic::Status::deadline_exceeded(message)
        } else {
            tracing::warn!(container_id = id, %error, "container metrics collection failed");
            tonic::Status::internal(message)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_process_observations_require_verified_population() {
        let zero = ProcessMetrics::default();
        assert_eq!(
            process_observation(Ok(zero), || cgroup_populated(b"populated 0\nfrozen 0\n")).unwrap(),
            None
        );
        assert_eq!(
            process_observation(Ok(zero), || cgroup_populated(b"populated 1\nfrozen 0\n")).unwrap(),
            Some(zero)
        );
        let observed = ProcessMetrics {
            processes: 1,
            file_descriptors: 2,
            sockets: 1,
        };
        assert_eq!(
            process_observation(Ok(observed), || panic!("unexpected population probe")).unwrap(),
            Some(observed)
        );
    }

    #[test]
    fn failed_process_or_population_reads_are_not_empty_samples() {
        let denied = io::ErrorKind::PermissionDenied;
        assert_eq!(
            process_observation(Err(denied.into()), || panic!("unexpected population probe"))
                .unwrap_err()
                .kind(),
            denied
        );
        assert_eq!(
            process_observation(Ok(ProcessMetrics::default()), || Err(denied.into()))
                .unwrap_err()
                .kind(),
            denied
        );
        for invalid in [
            b"frozen 0\n".as_slice(),
            b"populated 2\n",
            b"populated 0\npopulated 1\n",
            b"populated min\n",
        ] {
            assert_eq!(
                process_observation(Ok(ProcessMetrics::default()), || cgroup_populated(invalid))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
    }
}
