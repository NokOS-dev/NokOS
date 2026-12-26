//! Read allocated blocks from a snapshot upper directory and capacity from
//! its backing filesystem. A sample never follows a workload symlink or
//! traverses a child mount, even if it is backed by the same device.

use std::collections::HashSet;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::time::{Duration, Instant};

use rustix::fs::{
    self, Dir, FileType, Mode, OFlags, ResolveFlags, Stat, fstat, fstatvfs, major, minor, openat2,
};
use rustix::io::Errno;

use super::{Overlay, SnapshotError, io_error};

const BELOW: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::DIRECTORY);

// Limits apply to one upper scan. A partial scan is never a complete sample.
const MAX_ENTRIES: usize = 16_384;
const MAX_DEPTH: usize = 64;
const SCAN_TIME: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpperMetrics {
    pub device_major: u32,
    pub device_minor: u32,
    pub allocated_bytes: u64,
    pub backing_bytes: u64,
    pub backing_inodes: u64,
    pub backing_free_inodes: u64,
}

impl Overlay {
    /// Collects metrics only from a runtime-owned upper directory.
    /// Backing capacity is filesystem-wide, not a container quota.
    pub fn upper_metrics(&self, id: &str) -> Result<UpperMetrics, SnapshotError> {
        let dir = self.dir(id)?;
        let measure = || -> io::Result<UpperMetrics> {
            let root = fs::open(&self.root, DIRECTORY, Mode::empty())?;
            let container = openat2(&root, id, DIRECTORY, Mode::empty(), BELOW)?;
            let upper = openat2(&container, "upper", DIRECTORY, Mode::empty(), BELOW)?;
            read_upper_metrics(upper.as_fd(), Instant::now() + SCAN_TIME)
        };
        measure().map_err(io_error(format!("measure {}", dir.join("upper").display())))
    }
}

/// Measures an already verified, pinned upper directory. The caller owns
/// its association with the container and revalidates that generation.
/// Scans stop between operations at the earlier of the caller's deadline and
/// the local scan limit.
pub fn read_upper_metrics(upper: BorrowedFd<'_>, deadline: Instant) -> io::Result<UpperMetrics> {
    let mut scan = Scan {
        remaining: MAX_ENTRIES,
        deadline: deadline.min(Instant::now() + SCAN_TIME),
        seen: HashSet::new(),
        bytes: 0,
    };
    scan.check_deadline()?;
    let stat = fstat(upper)?;
    let capacity = fstatvfs(upper)?;
    scan.add(&stat)?;
    scan.walk(upper, 0)?;
    scan.check_deadline()?;
    Ok(UpperMetrics {
        device_major: major(stat.st_dev),
        device_minor: minor(stat.st_dev),
        allocated_bytes: scan.bytes,
        backing_bytes: capacity
            .f_blocks
            .checked_mul(capacity.f_frsize)
            .ok_or_else(|| invalid("backing filesystem capacity overflow"))?,
        backing_inodes: capacity.f_files,
        backing_free_inodes: capacity.f_ffree,
    })
}

struct Scan {
    remaining: usize,
    deadline: Instant,
    seen: HashSet<(u64, u64)>,
    bytes: u64,
}

impl Scan {
    fn check_deadline(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "snapshot metrics time budget exceeded",
            ));
        }
        Ok(())
    }

    fn walk(&mut self, dir: BorrowedFd<'_>, depth: usize) -> io::Result<()> {
        self.check_deadline()?;
        if depth >= MAX_DEPTH {
            return Err(invalid("snapshot metrics directory depth exceeded"));
        }
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            self.remaining = self
                .remaining
                .checked_sub(1)
                .ok_or_else(|| invalid("snapshot metrics entry budget exceeded"))?;
            self.check_deadline()?;

            // For a symlink, O_PATH | O_NOFOLLOW returns the symlink itself.
            // No contents are opened, and metadata belongs to the pinned entry.
            let entry = match openat2(
                dir,
                name,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                BELOW,
            ) {
                Ok(entry) => entry,
                Err(Errno::NOENT | Errno::XDEV) => continue,
                Err(error) => return Err(error.into()),
            };
            let stat = fstat(&entry)?;
            self.add(&stat)?;
            if FileType::from_raw_mode(stat.st_mode).is_dir() {
                let child = openat2(&entry, ".", DIRECTORY, Mode::empty(), BELOW)?;
                self.walk(child.as_fd(), depth + 1)?;
            }
        }
        Ok(())
    }

    fn add(&mut self, stat: &Stat) -> io::Result<()> {
        if self.seen.insert((stat.st_dev, stat.st_ino)) {
            let blocks = u64::try_from(stat.st_blocks)
                .map_err(|_| invalid("negative allocated block count"))?;
            self.bytes = blocks
                .checked_mul(512)
                .and_then(|bytes| self.bytes.checked_add(bytes))
                .ok_or_else(|| invalid("allocated snapshot bytes overflow"))?;
        }
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};

    use super::*;

    #[test]
    fn counts_only_pinned_upper_and_deduplicates_hard_links() {
        let root = std::env::temp_dir().join(format!("nok-upper-metrics-{}", std::process::id()));
        let dir = root.join("fixture");
        let upper = dir.join("upper");
        fs::create_dir_all(&upper).unwrap();
        let pinned = fs::File::open(&upper).unwrap();
        assert_eq!(
            read_upper_metrics(pinned.as_fd(), Instant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        fs::create_dir(upper.join("subdir")).unwrap();
        let sibling = dir.join("lower");
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("unrelated"), vec![3; 64 * 1024]).unwrap();
        let file = upper.join("subdir/file");
        let link = upper.join("outside");
        fs::write(&file, vec![1; 8 * 1024]).unwrap();
        fs::hard_link(&file, upper.join("alias")).unwrap();
        symlink(&sibling, &link).unwrap();

        let expected_blocks: u64 = [&upper, &upper.join("subdir"), &file, &link]
            .into_iter()
            .map(|path| fs::symlink_metadata(path).unwrap().blocks())
            .sum();
        let metrics = Overlay::new(&root).upper_metrics("fixture").unwrap();
        assert_eq!(metrics.allocated_bytes, expected_blocks * 512);
        assert!(metrics.backing_bytes >= metrics.allocated_bytes);
        assert!(metrics.backing_inodes >= metrics.backing_free_inodes);
        assert!(matches!(
            Overlay::new(&root).upper_metrics("../fixture"),
            Err(SnapshotError::Id(_))
        ));
        fs::remove_dir_all(root).unwrap();
    }
}
