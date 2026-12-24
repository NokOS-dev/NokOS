//! Generation journal and ownership checks for pod-init resources.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use nok_common::{fs::write_atomic_private, proc_stat};
use rustix::fs::{AtFlags, CWD, FlockOperation, FsWord, StatxFlags};
use rustix::mount::UnmountFlags;
use rustix::process::{Pid, PidfdFlags, Signal, WaitId, WaitIdOptions};
use serde::{Deserialize, Serialize};

use super::super::recovery::DEFAULT_PARENT;
use super::super::{CGROUP_ROOT, SANDBOX_DIR, readable};
use super::TIMEOUT;

const STATE: &str = "pod-pid.json";
const VERSION: u32 = 1;
const CGROUP2_MAGIC: FsWord = 0x6367_7270;
const NSFS_MAGIC: FsWord = 0x6e73_6673;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    dev: u64,
    ino: u64,
}

impl From<Metadata> for Identity {
    fn from(meta: Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Process {
    pid: u32,
    start: u64,
    namespace: Identity,
}

impl Process {
    pub(super) fn capture(pid: u32) -> io::Result<(Self, File)> {
        let start =
            proc_stat::read_start_time(pid).ok_or_else(|| fault("missing PID 1 start time"))?;
        let namespace_path = format!("/proc/{pid}/ns/pid");
        let ns = File::open(&namespace_path)?;
        let namespace = Identity::from(ns.metadata()?);
        let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
        require(
            namespace != fs::metadata("/proc/self/ns/pid")?.into()
                && status.lines().any(|line| {
                    line.strip_prefix("NSpid:")
                        .and_then(|ids| ids.split_whitespace().last())
                        == Some("1")
                }),
            "child is not PID 1 in a distinct namespace",
        )?;
        Ok((
            Self {
                pid,
                start,
                namespace,
            },
            ns,
        ))
    }

    fn live(&self, leaf: &Path) -> io::Result<Option<OwnedFd>> {
        let pid = i32::try_from(self.pid).ok().and_then(Pid::from_raw);
        let pid = pid
            .filter(|pid| pid.as_raw_nonzero().get() > 1)
            .ok_or_else(|| fault("invalid host PID 1 identity"))?;
        let fd = match rustix::process::pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let start = proc_stat::read_start_time(self.pid);
        require(
            start.is_none_or(|start| start == self.start),
            "PID 1 start time changed",
        )?;
        if readable(fd.as_fd(), Some(Duration::ZERO)) {
            return Ok(None);
        }
        let matched: io::Result<bool> = (|| {
            let ns = fs::metadata(format!("/proc/{pid}/ns/pid"))?;
            Ok(start == Some(self.start)
                && Identity::from(ns) == self.namespace
                && Path::new(&membership(&pid.to_string())?)
                    == leaf
                        .strip_prefix(CGROUP_ROOT)
                        .map(|path| Path::new("/").join(path))
                        .map_err(io::Error::other)?)
        })();
        if readable(fd.as_fd(), Some(Duration::ZERO)) {
            return Ok(None);
        }
        require(matched?, "PID 1 identity or cgroup membership changed")?;
        Ok(Some(fd))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Preparing,
    CommitPending,
    Committed,
    Stopping,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
    version: u32,
    generation: String,
    parent: PathBuf,
    parent_identity: Identity,
    sandbox_identity: Identity,
    ns_identity: Identity,
    pub(super) phase: Phase,
    leaf: Option<Identity>,
    placeholder: Option<Identity>,
    pub(super) process: Option<Process>,
}

pub(super) struct Generation {
    id: String,
    parent: PathBuf,
    dir: PathBuf,
    journal: PathBuf,
    pin: PathBuf,
    pub(super) ns: PathBuf,
    pub(super) leaf: PathBuf,
    lock: File,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pin {
    Missing,
    Placeholder,
    Mounted,
}

impl Generation {
    pub(super) fn open(id: &str, parent: &Path) -> io::Result<Self> {
        require(
            id.len() == 64
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "expected the full sandbox generation ID",
        )?;
        let root = Path::new(CGROUP_ROOT);
        let relative = parent.strip_prefix(root).map_err(io::Error::other)?;
        require(
            relative.components().next().is_some()
                && relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "expected a Pod cgroup below the cgroup root",
        )?;
        require(
            !parent.starts_with(root.join(DEFAULT_PARENT)),
            "Pod cgroup overlaps the container sweep subtree",
        )?;
        if present(parent)?.is_some() {
            check_parent(parent)?;
        }

        let dir = Path::new(SANDBOX_DIR).join(id);
        let lock =
            lock_sandbox(&dir)?.ok_or_else(|| fault("sandbox generation directory missing"))?;
        let ns = dir.join(crate::sandbox::NS_DIR);
        let private = mount_id(Path::new(SANDBOX_DIR))?;
        let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
        require(
            mountinfo.lines().any(|line| {
                let mut fields = line.split_whitespace();
                fields.next().and_then(|id| id.parse::<u64>().ok()) == Some(private)
                    && fields.nth(3) == Some(SANDBOX_DIR)
                    && fields
                        .skip(1)
                        .take_while(|field| *field != "-")
                        .all(|field| !field.starts_with("shared:") && !field.starts_with("master:"))
            }),
            "sandbox root must be a private mount",
        )?;
        owned_directory(&dir, 0o022)?;
        owned_directory(&ns, 0o077)?;
        require(
            mount_id(&dir)? == private && mount_id(&ns)? == private,
            "sandbox directory is outside the private mount",
        )?;
        Ok(Self {
            id: id.to_owned(),
            parent: parent.to_owned(),
            journal: dir.join(STATE),
            pin: ns.join("pid"),
            dir,
            ns,
            leaf: parent.join(format!("pod-init-{id}")),
            lock,
        })
    }

    fn check_paths(&self, journal: &Journal) -> io::Result<()> {
        check_parent(&self.parent)?;
        let private = mount_id(Path::new(SANDBOX_DIR))?;
        require(
            owned_directory(&self.dir, 0o022)? == journal.sandbox_identity
                && owned_directory(&self.ns, 0o077)? == journal.ns_identity
                && mount_id(&self.dir)? == private
                && mount_id(&self.ns)? == private
                && Identity::from(fs::symlink_metadata(&self.parent)?) == journal.parent_identity,
            "pod-init sandbox, namespace directory or Pod cgroup parent identity changed",
        )
    }

    fn load(&self) -> io::Result<Option<Journal>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&self.journal)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                require(
                    present(&self.leaf)?.is_none() && present(&self.pin)?.is_none(),
                    "pod-init artifacts without a journal",
                )?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        require(
            meta.is_file() && meta.uid() == 0 && meta.mode() & 0o777 == 0o600 && meta.len() <= 4096,
            "invalid private pod-init journal",
        )?;
        let journal: Journal = serde_json::from_reader(file.take(4096))?;
        require(
            journal.version == VERSION
                && journal.generation == self.id
                && journal.parent == self.parent
                && (!matches!(journal.phase, Phase::CommitPending | Phase::Committed)
                    || (journal.process.is_some()
                        && journal.leaf.is_some()
                        && journal.placeholder.is_some())),
            "pod-init journal does not describe this generation",
        )?;
        self.check_paths(&journal)?;
        Ok(Some(journal))
    }

    pub(super) fn save(&self, journal: &Journal) -> io::Result<()> {
        self.check_paths(journal)?;
        write_atomic_private(&self.journal, &serde_json::to_vec(journal)?).map_err(io::Error::other)
    }

    pub(super) fn begin(&self) -> io::Result<Journal> {
        require(self.load()?.is_none(), "pod-init already has a journal")?;
        require(self.parent.is_dir(), "Pod cgroup must already exist")?;
        let journal = Journal {
            version: VERSION,
            generation: self.id.clone(),
            parent: self.parent.clone(),
            parent_identity: fs::symlink_metadata(&self.parent)?.into(),
            sandbox_identity: self.lock.metadata()?.into(),
            ns_identity: owned_directory(&self.ns, 0o077)?,
            phase: Phase::Preparing,
            leaf: None,
            placeholder: None,
            process: None,
        };
        self.save(&journal)?;
        Ok(journal)
    }

    pub(super) fn create_leaf(&self, journal: &mut Journal) -> io::Result<()> {
        // A crash between mkdir and the identity write is ambiguous. Stop
        // and remove preserve an unrecorded leaf even when it looks empty.
        self.check_paths(journal)?;
        fs::create_dir(&self.leaf)?;
        journal.leaf = Some(fs::symlink_metadata(&self.leaf)?.into());
        self.save(journal)?;
        self.check_launch_leaf(journal)?;
        crate::cgroup::apply(
            &self.leaf,
            &[
                ("pids.max".into(), "2".into()),
                ("memory.max".into(), (16 * 1024 * 1024).to_string()),
            ],
        )
    }

    pub(super) fn check_launch_leaf(&self, journal: &Journal) -> io::Result<()> {
        self.check_paths(journal)?;
        require(
            self.check_leaf(journal, None)?,
            "pod-init cgroup leaf disappeared",
        )
    }

    pub(super) fn create_pin_file(&self, journal: &mut Journal) -> io::Result<()> {
        self.check_paths(journal)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.pin)?;
        journal.placeholder = Some(file.metadata()?.into());
        self.save(journal)
    }

    pub(super) fn bind_pin(&self, journal: &Journal, namespace: &File) -> io::Result<()> {
        self.check_paths(journal)?;
        require(
            self.pin(journal)? == Pin::Placeholder,
            "pod-init pin placeholder changed",
        )?;
        rustix::mount::mount_bind(
            format!("/proc/self/fd/{}", namespace.as_raw_fd()),
            &self.pin,
        )?;
        Ok(())
    }

    fn pin(&self, journal: &Journal) -> io::Result<Pin> {
        let Some(meta) = present(&self.pin)? else {
            return Ok(Pin::Missing);
        };
        let identity = Identity::from(meta);
        if Some(identity) == journal.placeholder {
            return Ok(Pin::Placeholder);
        }
        require(
            journal
                .process
                .as_ref()
                .is_some_and(|process| process.namespace == identity)
                && rustix::fs::statfs(&self.pin)?.f_type == NSFS_MAGIC,
            "pod-init pin identity changed",
        )?;
        Ok(Pin::Mounted)
    }

    fn leaf_exists(&self, journal: &Journal) -> io::Result<bool> {
        let Some(meta) = present(&self.leaf)? else {
            return Ok(false);
        };
        require(
            meta.is_dir() && Some(meta.into()) == journal.leaf,
            "pod-init cgroup leaf identity is missing or changed",
        )?;
        Ok(true)
    }

    fn check_leaf(&self, journal: &Journal, pid: Option<u32>) -> io::Result<bool> {
        if !self.leaf_exists(journal)? {
            require(pid.is_none(), "live pod-init has no owned cgroup leaf")?;
            return Ok(false);
        }
        for entry in fs::read_dir(&self.leaf)? {
            require(
                !entry?.file_type()?.is_dir(),
                "pod-init cgroup contains a descendant cgroup",
            )?;
        }
        let procs = fs::read_to_string(self.leaf.join("cgroup.procs"))?;
        let mut members = procs.split_whitespace();
        let matches = match pid {
            Some(pid) => members.next().and_then(|raw| raw.parse::<u32>().ok()) == Some(pid),
            None => fs::read_to_string(self.leaf.join("cgroup.events"))?
                .lines()
                .any(|line| line == "populated 0"),
        };
        require(
            matches && members.next().is_none(),
            "pod-init cgroup is populated by unexpected tasks",
        )?;
        Ok(true)
    }

    fn inspect(&self, journal: &Journal) -> io::Result<Option<OwnedFd>> {
        self.check_paths(journal)?;
        let pin = self.pin(journal)?;
        let handed_off = matches!(journal.phase, Phase::CommitPending | Phase::Committed);
        if handed_off {
            require(
                pin == Pin::Mounted && self.leaf_exists(journal)?,
                "pod-init handoff artifacts are missing",
            )?;
        }
        let live = match &journal.process {
            Some(process) => process.live(&self.leaf)?,
            None => None,
        };
        if live.is_some() {
            require(
                pin == Pin::Mounted
                    || (pin == Pin::Placeholder && journal.phase != Phase::Committed),
                "live pod-init pin is missing or unmounted",
            )?;
        }
        self.check_leaf(
            journal,
            live.as_ref()
                .and_then(|_| journal.process.as_ref().map(|p| p.pid)),
        )?;
        Ok(live)
    }

    pub(super) fn check_ready(&self, journal: &Journal) -> io::Result<()> {
        require(
            self.pin(journal)? == Pin::Mounted,
            "pod-init pin is not mounted",
        )?;
        require(
            self.inspect(journal)?.is_some(),
            "pod-init exited before handoff",
        )
    }

    pub(super) fn status(&self) -> io::Result<&'static str> {
        let Some(journal) = self.load()? else {
            return Ok("absent");
        };
        let alive = self.inspect(&journal)?.is_some();
        Ok(match (journal.phase, alive) {
            (Phase::Committed, true) => "ready",
            (Phase::Committed, false) => "dead",
            (Phase::Preparing, _) => "preparing",
            (Phase::CommitPending, _) => "commit_pending",
            (Phase::Stopping, _) => "stopping",
        })
    }

    fn stop_live(&self, journal: &mut Journal) -> io::Result<()> {
        let mut live = self.inspect(journal)?;
        if journal.phase != Phase::Stopping {
            journal.phase = Phase::Stopping;
            self.save(journal)?;
            live = self.inspect(journal)?;
        }
        if let Some(fd) = live {
            match rustix::process::pidfd_send_signal(&fd, Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(error) => return Err(error.into()),
            }
            require(
                readable(fd.as_fd(), Some(TIMEOUT)),
                "timed out stopping pod-init",
            )?;
            // Only the launcher's rollback can still be its direct parent.
            match rustix::process::waitid(
                WaitId::PidFd(fd.as_fd()),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
            ) {
                Ok(_) | Err(rustix::io::Errno::CHILD) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(super) fn stop(&self) -> io::Result<()> {
        if let Some(mut journal) = self.load()? {
            self.stop_live(&mut journal)?;
        }
        Ok(())
    }

    pub(super) fn remove(&self) -> io::Result<()> {
        let Some(mut journal) = self.load()? else {
            return Ok(());
        };
        self.stop_live(&mut journal)?;
        self.check_paths(&journal)?;
        self.check_leaf(&journal, None)?;
        if self.pin(&journal)? == Pin::Mounted {
            rustix::mount::unmount(&self.pin, UnmountFlags::empty())?;
        }
        if self.pin(&journal)? == Pin::Placeholder {
            fs::remove_file(&self.pin)?;
        }
        self.check_paths(&journal)?;
        if self.check_leaf(&journal, None)? {
            fs::remove_dir(&self.leaf)?;
        }
        self.check_paths(&journal)?;
        fs::remove_file(&self.journal)
    }
}

pub(super) fn membership(pid: &str) -> io::Result<String> {
    fs::read_to_string(format!("/proc/{pid}/cgroup"))?
        .lines()
        .find_map(|line| {
            line.strip_prefix("0::")
                .filter(|path| path.starts_with('/'))
        })
        .map(str::to_owned)
        .ok_or_else(|| fault("missing cgroup v2 membership"))
}

pub(in crate::linux) fn lock_sandbox(dir: &Path) -> io::Result<Option<File>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(dir)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive)
        .map_err(|error| fault(&format!("sandbox lock: {error}")))?;
    require(
        Identity::from(file.metadata()?) == fs::symlink_metadata(dir)?.into(),
        "sandbox directory identity changed",
    )?;
    Ok(Some(file))
}

pub(in crate::linux) fn has_state(dir: &Path) -> io::Result<bool> {
    Ok(present(&dir.join(STATE))?.is_some()
        || present(&dir.join(crate::sandbox::NS_DIR).join("pid"))?.is_some())
}

fn owned_directory(path: &Path, forbidden_mode: u32) -> io::Result<Identity> {
    let meta = fs::symlink_metadata(path)?;
    require(
        meta.is_dir() && meta.uid() == 0 && meta.mode() & forbidden_mode == 0,
        "unsafe sandbox directory",
    )?;
    Ok(meta.into())
}

fn check_parent(path: &Path) -> io::Result<()> {
    require(
        fs::canonicalize(path)? == path && mount_id(path)? == mount_id(Path::new(CGROUP_ROOT))?,
        "Pod cgroup path contains an alias or crosses a mount",
    )?;
    require(
        rustix::fs::statfs(path)?.f_type == CGROUP2_MAGIC,
        "Pod cgroup is not on cgroup v2",
    )
}

fn mount_id(path: &Path) -> io::Result<u64> {
    let stat = rustix::fs::statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID)?;
    require(
        stat.stx_mask & StatxFlags::MNT_ID.bits() != 0,
        "mount identity is not available",
    )?;
    Ok(stat.stx_mnt_id)
}

fn present(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn fault(message: &str) -> io::Error {
    io::Error::other(message)
}

fn require(ok: bool, message: &str) -> io::Result<()> {
    if ok { Ok(()) } else { Err(fault(message)) }
}
