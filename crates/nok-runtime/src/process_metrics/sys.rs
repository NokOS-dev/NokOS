//! Read-only sampling through pinned host kernel filesystem directories.

use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use nok_common::proc_stat;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{
    AtFlags, FileType, FsWord, Mode, OFlags, PROC_SUPER_MAGIC, RawDir, ResolveFlags, fstat,
    fstatfs, openat2, readlinkat_raw, statat,
};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use super::{ProcessMetrics, parse};

const CGROUP2_MAGIC: FsWord = 0x6367_7270;
const MAX_PROC_BYTES: usize = 8 * 1024;
const MAX_PROCS_BYTES: usize = 128 * 1024;
const MAX_DEPTH: usize = 32;
const MAX_ENTRIES: usize = 65_536;
const SAMPLE_TIME: Duration = Duration::from_secs(1);
const DIRECTORY: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY);
const RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_XDEV)
    .union(ResolveFlags::NO_SYMLINKS);

/// Samples the workload associated with a pinned cgroup directory. The caller
/// must verify the workload generation before and after the call, supply the
/// trusted host procfs and cgroup v2 mount roots, and use their host PID and
/// cgroup namespaces. `membership` is the absolute path in that hierarchy as
/// reported by procfs.
///
/// Only confirmed process exits and FD entries that closed during enumeration
/// are skipped. Permission errors, ambiguous membership, and exhausted bounds
/// fail the entire sample. The time budget is checked between filesystem
/// operations, and the result is an observation over an interval.
pub fn read_process_metrics(
    cgroup: BorrowedFd<'_>,
    cgroup_root: BorrowedFd<'_>,
    procfs: BorrowedFd<'_>,
    membership: &Path,
) -> io::Result<ProcessMetrics> {
    read_process_metrics_until(
        cgroup,
        cgroup_root,
        procfs,
        membership,
        Instant::now() + SAMPLE_TIME,
    )
}

/// Samples the same verified subtree as [read_process_metrics], stopping
/// between operations at the earlier of the caller's deadline and local limit.
pub fn read_process_metrics_until(
    cgroup: BorrowedFd<'_>,
    cgroup_root: BorrowedFd<'_>,
    procfs: BorrowedFd<'_>,
    membership: &Path,
    deadline: Instant,
) -> io::Result<ProcessMetrics> {
    if !parse::cgroup_path(membership.as_os_str().as_bytes()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute non-root cgroup membership",
        ));
    }
    let mut sample = Sample {
        procfs,
        cgroup_root,
        budget: Budget {
            deadline: deadline.min(Instant::now() + SAMPLE_TIME),
            entries: MAX_ENTRIES,
        },
        seen: HashSet::new(),
        counts: ProcessMetrics::default(),
    };
    sample.budget.check()?;
    if fstatfs(cgroup_root)?.f_type != CGROUP2_MAGIC || fstatfs(procfs)?.f_type != PROC_SUPER_MAGIC
    {
        return Err(invalid("expected host cgroup v2 and procfs directories"));
    }
    // Give getdents an independent directory offset, even when calls overlap.
    let directory = open_at(cgroup, c".", DIRECTORY, &sample.budget)?;
    sample.group(directory.as_fd(), membership, 0)?;
    sample.budget.check()?;
    Ok(sample.counts)
}

struct Sample<'a> {
    procfs: BorrowedFd<'a>,
    cgroup_root: BorrowedFd<'a>,
    budget: Budget,
    seen: HashSet<i32>,
    counts: ProcessMetrics,
}

impl Sample<'_> {
    fn group(&mut self, dir: BorrowedFd<'_>, membership: &Path, depth: usize) -> io::Result<()> {
        self.budget.check()?;
        if depth > MAX_DEPTH {
            return Err(io::Error::other("process metrics cgroup depth exhausted"));
        }
        self.verify_directory(dir, membership)?;

        // A threaded child has no readable cgroup.procs of its own.
        // Propagate that error instead of returning a partial subtree count.
        let pids = read_file(dir, c"cgroup.procs", MAX_PROCS_BYTES, &self.budget)?;
        let mut local = HashSet::new();
        if !pids.is_empty() {
            let lines = pids
                .strip_suffix(b"\n")
                .ok_or_else(|| invalid("unterminated cgroup.procs"))?;
            for line in lines.split(|b| *b == b'\n') {
                self.budget.entry()?;
                let pid = parse::tgid(line)?;
                // The kernel can repeat a TGID within a cgroup.procs read.
                if !local.insert(pid) {
                    continue;
                }
                if !self.seen.insert(pid) {
                    return Err(ambiguous("TGID observed in more than one cgroup"));
                }
                let Some(fds) = self.process(pid, membership)? else {
                    continue;
                };
                self.counts.processes += 1;
                self.counts.file_descriptors += fds.total;
                self.counts.sockets += fds.sockets;
            }
        }

        let mut buffer = [MaybeUninit::uninit(); 4096];
        let mut children = RawDir::new(dir, &mut buffer);
        loop {
            self.budget.check()?;
            let Some(entry) = children.next().transpose()? else {
                break;
            };
            self.budget.entry()?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let kind = match entry.file_type() {
                FileType::Unknown => {
                    FileType::from_raw_mode(statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode)
                }
                kind => kind,
            };
            if !kind.is_dir() {
                continue;
            }
            let child = open_at(dir, name, DIRECTORY, &self.budget)?;
            if fstat(&child)?.st_ino != entry.ino() {
                return Err(ambiguous("child cgroup changed during enumeration"));
            }
            let path = membership.join(OsStr::from_bytes(name.to_bytes()));
            if !parse::cgroup_path(path.as_os_str().as_bytes()) {
                return Err(invalid("ambiguous child cgroup name"));
            }
            self.group(child.as_fd(), &path, depth + 1)?;
        }

        self.verify_directory(dir, membership)
    }

    fn verify_directory(&self, dir: BorrowedFd<'_>, membership: &Path) -> io::Result<()> {
        self.budget.check()?;
        // Every membership was either validated at entry or built from a
        // single child name and validated before descent.
        let relative = membership
            .strip_prefix("/")
            .map_err(|_| invalid("expected absolute cgroup membership"))?;
        let current = openat2(
            self.cgroup_root,
            relative,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            RESOLVE,
        )?;
        let pinned = fstat(dir)?;
        let current = fstat(&current)?;
        if (pinned.st_dev, pinned.st_ino) != (current.st_dev, current.st_ino) {
            return Err(ambiguous("cgroup directory identity changed"));
        }
        Ok(())
    }

    fn process(&mut self, raw_pid: i32, membership: &Path) -> io::Result<Option<FdCounts>> {
        self.budget.check()?;
        let pid = Pid::from_raw(raw_pid).ok_or_else(|| invalid("invalid process ID"))?;
        let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(Errno::SRCH) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if exited(pidfd.as_fd())? {
            return Ok(None);
        }

        let result = self.process_fds(raw_pid, membership);
        let gone = exited(pidfd.as_fd())?;
        match result {
            Ok(_) if gone => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if gone {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("process metrics for live TGID {raw_pid}: {error}"),
                    ))
                }
            }
            Ok(counts) => Ok(Some(counts)),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("process metrics for TGID {raw_pid}: {error}"),
            )),
        }
    }

    fn process_fds(&mut self, pid: i32, membership: &Path) -> io::Result<FdCounts> {
        let name = CString::new(pid.to_string()).map_err(io::Error::other)?;
        let proc = open_at(self.procfs, name.as_c_str(), DIRECTORY, &self.budget)?;
        let start = process_start(proc.as_fd(), &self.budget)?;
        check_membership(proc.as_fd(), membership, &self.budget)?;

        let fds = open_at(proc.as_fd(), c"fd", DIRECTORY, &self.budget)?;
        let counts = count_fds(fds.as_fd(), &mut self.budget)?;

        check_membership(proc.as_fd(), membership, &self.budget)?;
        if process_start(proc.as_fd(), &self.budget)? != start {
            return Err(ambiguous("process start time changed"));
        }
        Ok(counts)
    }
}

fn check_membership(proc: BorrowedFd<'_>, expected: &Path, budget: &Budget) -> io::Result<()> {
    let data = read_file(proc, c"cgroup", MAX_PROC_BYTES, budget)?;
    if parse::membership(&data)? != expected.as_os_str().as_bytes() {
        return Err(ambiguous("process cgroup membership changed"));
    }
    Ok(())
}

fn process_start(proc: BorrowedFd<'_>, budget: &Budget) -> io::Result<u64> {
    let data = read_file(proc, c"stat", MAX_PROC_BYTES, budget)?;
    let state = data
        .iter()
        .rposition(|byte| *byte == b')')
        .and_then(|close| data[close + 1..].strip_prefix(b" "))
        .and_then(|tail| tail.first());
    if matches!(state, Some(b'Z' | b'X' | b'x')) {
        // The group leader can exit while other threads are still alive.
        // In that case the pidfd is not readable, so this is a sample error.
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "thread group leader has exited",
        ));
    }
    proc_stat::start_time(&data).ok_or_else(|| invalid("invalid proc stat start time"))
}

#[derive(Debug, Default)]
struct FdCounts {
    total: u64,
    sockets: u64,
}

fn count_fds(dir: BorrowedFd<'_>, budget: &mut Budget) -> io::Result<FdCounts> {
    let mut counts = FdCounts::default();
    let mut buffer = [MaybeUninit::uninit(); 4096];
    let mut entries = RawDir::new(dir, &mut buffer);
    // A socket target fits in this buffer even with a 64-bit inode. We never
    // need the full contents of longer targets.
    let mut target = [0; 64];
    loop {
        budget.check()?;
        let Some(entry) = entries.next().transpose()? else {
            return Ok(counts);
        };
        budget.entry()?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if !parse::fd_name(name.to_bytes()) {
            return Err(invalid("invalid proc fd entry name"));
        }
        let size = match readlinkat_raw(dir, name, &mut target[..]) {
            Ok(size) => size,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        counts.total += 1;
        counts.sockets += u64::from(size < target.len() && parse::socket_link(&target[..size]));
    }
}

fn open_at(
    dir: BorrowedFd<'_>,
    name: &CStr,
    flags: OFlags,
    budget: &Budget,
) -> io::Result<OwnedFd> {
    budget.check()?;
    Ok(openat2(
        dir,
        name,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        RESOLVE,
    )?)
}

fn read_file(
    dir: BorrowedFd<'_>,
    name: &CStr,
    limit: usize,
    budget: &Budget,
) -> io::Result<Vec<u8>> {
    let file = open_at(dir, name, OFlags::RDONLY, budget)?;
    let mut input = File::from(file).take(limit as u64 + 1);
    let mut data = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        budget.check()?;
        let size = input.read(&mut buffer)?;
        if size == 0 {
            return Ok(data);
        }
        if data.len() + size > limit {
            return Err(invalid("process metrics input exceeded byte bound"));
        }
        data.extend_from_slice(&buffer[..size]);
    }
}

fn exited(pidfd: BorrowedFd<'_>) -> io::Result<bool> {
    let mut fd = [PollFd::new(&pidfd, PollFlags::IN)];
    poll(&mut fd, Some(&Timespec::default()))?;
    let flags = fd[0].revents();
    if flags.intersects(PollFlags::ERR | PollFlags::NVAL) {
        return Err(io::Error::other("process metrics pidfd poll failed"));
    }
    Ok(flags.intersects(PollFlags::IN | PollFlags::HUP))
}

struct Budget {
    deadline: Instant,
    entries: usize,
}

impl Budget {
    fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "process metrics time budget exhausted",
            ));
        }
        Ok(())
    }

    fn entry(&mut self) -> io::Result<()> {
        self.check()?;
        self.entries = self
            .entries
            .checked_sub(1)
            .ok_or_else(|| io::Error::other("process metrics entry budget exhausted"))?;
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn ambiguous(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, message)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::process::Command;

    use rustix::fs::open;

    use super::*;
    use crate::log::TempDir;

    fn budget(entries: usize) -> Budget {
        Budget {
            deadline: Instant::now() + Duration::from_secs(5),
            entries,
        }
    }

    #[test]
    fn counts_real_socket_descriptors_including_duplicates() {
        let (left, right) = UnixStream::pair().unwrap();
        let duplicate = left.try_clone().unwrap();
        let procfs = open("/proc", DIRECTORY | OFlags::CLOEXEC, Mode::empty()).unwrap();
        let mut budget = budget(4096);
        let name = CString::new(std::process::id().to_string()).unwrap();
        let proc = open_at(procfs.as_fd(), &name, DIRECTORY, &budget).unwrap();
        let before = process_start(proc.as_fd(), &budget).unwrap();
        let fds = open_at(proc.as_fd(), c"fd", DIRECTORY, &budget).unwrap();
        let counts = count_fds(fds.as_fd(), &mut budget).unwrap();
        assert!(counts.sockets >= 3);
        assert!(counts.total > counts.sockets);
        assert_eq!(process_start(proc.as_fd(), &budget).unwrap(), before);
        drop((duplicate, left, right));
    }

    #[test]
    fn traverses_only_the_selected_subtree_and_checks_membership() {
        let dir = TempDir::new("process-metrics");
        let group = dir.0.join("group");
        let child = group.join("child");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(group.join("cgroup.procs"), b"").unwrap();
        std::fs::write(child.join("cgroup.procs"), b"").unwrap();
        std::fs::write(child.join("cgroup"), b"0::/group/child\n").unwrap();
        let root = open(&dir.0, DIRECTORY | OFlags::CLOEXEC, Mode::empty()).unwrap();
        let scope = open(&group, DIRECTORY | OFlags::CLOEXEC, Mode::empty()).unwrap();
        let leaf = open(&child, DIRECTORY | OFlags::CLOEXEC, Mode::empty()).unwrap();
        let mut sample = Sample {
            procfs: root.as_fd(), // Empty synthetic cgroup.procs files need no procfs.
            cgroup_root: root.as_fd(),
            budget: budget(128),
            seen: HashSet::new(),
            counts: ProcessMetrics::default(),
        };
        sample.group(scope.as_fd(), Path::new("/group"), 0).unwrap();
        assert_eq!(sample.counts, ProcessMetrics::default());
        check_membership(leaf.as_fd(), Path::new("/group/child"), &sample.budget).unwrap();
        assert_eq!(
            check_membership(leaf.as_fd(), Path::new("/group"), &sample.budget)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            sample
                .verify_directory(scope.as_fd(), Path::new("/group/child"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );

        // A failure in a descendant must fail the sample, even with an empty root.
        std::fs::write(child.join("cgroup.procs"), b"bad\n").unwrap();
        let scope = open(&group, DIRECTORY | OFlags::CLOEXEC, Mode::empty()).unwrap();
        assert_eq!(
            sample
                .group(scope.as_fd(), Path::new("/group"), 0)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn recognizes_reaped_pidfd() {
        let mut child = Command::new("/bin/true").spawn().unwrap();
        let pid = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        let pidfd = pidfd_open(pid, PidfdFlags::empty()).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(exited(pidfd.as_fd()).unwrap());
    }

    #[test]
    fn rejects_expired_request_before_opening_cgroup_files() {
        let fd = open(".", DIRECTORY | OFlags::CLOEXEC, Mode::empty()).unwrap();
        assert_eq!(
            read_process_metrics_until(
                fd.as_fd(),
                fd.as_fd(),
                fd.as_fd(),
                Path::new("/nok/container"),
                Instant::now(),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn reports_exhausted_budgets() {
        let mut budget = budget(1);
        budget.entry().unwrap();
        assert!(budget.entry().is_err());
        budget.deadline = Instant::now();
        assert_eq!(budget.check().unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
