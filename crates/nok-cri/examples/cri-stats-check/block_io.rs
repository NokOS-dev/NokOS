//! Check block writes charged to the live CRI container on the guest STATE disk.

use std::fs;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nok_cri::metrics::{ContainerLabels, io_samples};
use nok_cri::v1::{ExecSyncRequest, ExecSyncResponse, MetricType};
use nok_image::snapshot::ROOT;
use nok_runtime::cgroup::io_metrics::{IoDeviceStats, read_io_metrics};
use rustix::fs::{Mode, OFlags, fstat, fstatfs, major, minor, open};
use tonic::client::Grpc;
use tonic::transport::Channel;

use super::linux::{POLL, Result, rpc};

const EXT4_MAGIC: rustix::fs::FsWord = 0xef53;
const WRITE_BYTES: u64 = 256 * 1024;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(super) async fn check(
    client: &mut Grpc<Channel>,
    identity: ContainerLabels<'_>,
    cgroup: &Path,
) -> Result<()> {
    let id = identity.id;
    let upper = Path::new(ROOT).join(id).join("upper");
    let (partition, disk) = state_devices(&upper)?;
    let (major, minor) = disk.split_once(':').ok_or("invalid STATE disk device ID")?;
    let device = (major.parse()?, minor.parse()?);
    let group = open(cgroup, DIRECTORY, Mode::empty())?;
    let before = sample_disk(group.as_fd(), device)?;
    println!(
        "cri-stats: STATE block I/O baseline cgroup={} partition={partition} disk={disk} writes={before:?}",
        cgroup.display()
    );

    let reply: ExecSyncResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/ExecSync",
        ExecSyncRequest {
            container_id: id.to_owned(),
            cmd: ["/bin/check", "payload", "metrics-io-write"]
                .map(str::to_owned)
                .to_vec(),
            timeout: 10,
        },
    )
    .await?;
    if reply.exit_code != 0 {
        return Err(format!(
            "metrics-io-write exited {}: {}",
            reply.exit_code,
            String::from_utf8_lossy(&reply.stderr)
        )
        .into());
    }
    // The probe file is removed with the snapshot by the existing sandbox cleanup.
    let file = fs::metadata(upper.join("tmp/nok-metrics-io"))?;
    if !file.is_file() || file.len() != WRITE_BYTES {
        return Err(
            format!("direct-write probe: expected {WRITE_BYTES} bytes in the live upper").into(),
        );
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let after = loop {
        let sampled = sample_disk(group.as_fd(), device)?;
        if let Some(after) = sampled
            && observed_write(before, after)
        {
            break after;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{} io.stat disk {disk}: expected at least {WRITE_BYTES} additional write bytes and one write I/O, before={before:?} after={sampled:?}",
                cgroup.display()
            ).into());
        }
        tokio::time::sleep(POLL).await;
    };
    check_samples(identity, &disk, major, minor, after)?;
    println!(
        "cri-stats: STATE block I/O charged to container disk={disk} before={before:?} after={after:?}"
    );
    Ok(())
}

fn observed_write(before: Option<IoDeviceStats>, after: IoDeviceStats) -> bool {
    let (Some(bytes), Some(ios)) = (after.wbytes, after.wios) else {
        return false;
    };
    let enough_bytes = match before.and_then(|value| value.wbytes) {
        Some(before) => bytes
            .checked_sub(before)
            .is_some_and(|delta| delta >= WRITE_BYTES),
        None => bytes >= WRITE_BYTES,
    };
    let more_ios = match before.and_then(|value| value.wios) {
        Some(before) => ios > before,
        None => ios > 0,
    };
    enough_bytes && more_ios
}

/// The overlay upper is on the guest's ext4 partition. io.stat keys the
/// corresponding request queue by the whole virtio block device.
fn state_devices(upper: &Path) -> Result<(String, String)> {
    let fd = open(upper, DIRECTORY, Mode::empty())?;
    let device = fstat(&fd)?.st_dev;
    if fstatfs(&fd)?.f_type != EXT4_MAGIC || device != fs::metadata("/var")?.dev() {
        return Err(format!("{} is not on the ext4 STATE filesystem", upper.display()).into());
    }
    let partition = format!("{}:{}", major(device), minor(device));
    let path = fs::canonicalize(PathBuf::from("/sys/dev/block").join(&partition))?;
    if !path.join("partition").try_exists()? {
        return Err(format!("STATE device {partition} is not a block partition").into());
    }
    let parent = path
        .parent()
        .ok_or("STATE partition has no parent device")?;
    let disk = fs::read_to_string(parent.join("dev"))?.trim().to_owned();
    if disk.is_empty() || disk == partition {
        return Err(
            format!("STATE partition {partition} has invalid parent device {disk:?}").into(),
        );
    }
    Ok((partition, disk))
}

fn sample_disk(
    cgroup: BorrowedFd<'_>,
    (major, minor): (u32, u32),
) -> Result<Option<IoDeviceStats>> {
    let devices =
        read_io_metrics(cgroup)?.ok_or("io.stat is absent in the live container cgroup")?;
    Ok(devices
        .into_iter()
        .find(|sample| (sample.major, sample.minor) == (major, minor)))
}

fn check_samples(
    identity: ContainerLabels<'_>,
    disk: &str,
    major: &str,
    minor: &str,
    observed: IoDeviceStats,
) -> Result<()> {
    let samples = io_samples(identity, &[observed]);
    let device = [
        identity.container,
        disk,
        identity.id,
        identity.namespace,
        identity.pod,
    ];
    let operation = [
        identity.container,
        disk,
        identity.id,
        major,
        minor,
        identity.namespace,
        "Write",
        identity.pod,
    ];
    for (name, labels, value) in [
        (
            "container_fs_writes_bytes_total",
            device.as_slice(),
            observed.wbytes,
        ),
        (
            "container_fs_writes_total",
            device.as_slice(),
            observed.wios,
        ),
        (
            "container_blkio_device_usage_total",
            operation.as_slice(),
            observed.wbytes,
        ),
    ] {
        if !samples.iter().any(|sample| {
            sample.name == name
                && sample.metric_type() == MetricType::Counter
                && sample.timestamp == 0
                && sample.value.is_some_and(|v| Some(v.value) == value)
                && sample
                    .label_values
                    .iter()
                    .map(String::as_str)
                    .eq(labels.iter().copied())
        }) {
            return Err(
                format!("{name}: unexpected samples for STATE disk {disk}: {samples:?}").into(),
            );
        }
    }
    Ok(())
}
