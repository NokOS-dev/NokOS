//! Exercise the production nokd binary in the existing runtime VM boot.

use std::error::Error;
use std::fs::{self, File, Metadata};
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use nok_common::{fs::write_atomic_private, init_proto::ENV_FD, proc_stat};
use nok_runtime::sandbox::SandboxSpec;
use nok_runtime::{CGROUP_ROOT, Helper, SANDBOX_DIR, Sandboxes, cgroup};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{FdFlags, fcntl_dupfd_cloexec, fcntl_setfd};
use rustix::mount::UnmountFlags;
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, getppid, pidfd_open, pidfd_send_signal, waitid,
};
use rustix::thread::{LinkNameSpaceType, move_into_link_name_space};
use serde_json::Value;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const NOKD: &str = "/usr/bin/nokd-real";
const FIXTURE: &str = "/usr/bin/runtime-check";
const WORK: &str = "/run/runtime-check/pod-init";
const PARENT: &str = "/sys/fs/cgroup/pod-init-fixture";
const DEADLINE: Duration = Duration::from_secs(8);

struct Pod {
    id: String,
    dir: PathBuf,
    parent: PathBuf,
    leaf: PathBuf,
}

impl Pod {
    fn new(number: u32) -> Result<Self> {
        Self::new_in(number, Path::new(PARENT))
    }

    fn new_in(number: u32, parent: &Path) -> Result<Self> {
        let id = format!("{number:064x}");
        let dir = Path::new(SANDBOX_DIR).join(&id);
        sandboxes().create(&id, &SandboxSpec::default())?;
        let leaf = parent.join(format!("pod-init-{id}"));
        Ok(Self {
            id,
            dir,
            parent: parent.to_owned(),
            leaf,
        })
    }

    fn journal(&self) -> PathBuf {
        self.dir.join("pod-pid.json")
    }

    fn pin(&self) -> PathBuf {
        self.dir.join("ns/pid")
    }

    fn record(&self) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(self.journal())?)?)
    }

    fn init(&self) -> Result<Init> {
        let record = self.record()?;
        let raw = record["process"]["pid"]
            .as_u64()
            .ok_or("missing host PID")?;
        let start = record["process"]["start"]
            .as_u64()
            .ok_or("missing start time")?;
        let pid = pid(raw)?;
        let fd = pidfd_open(pid, PidfdFlags::empty())?;
        let init = Init { pid, fd };
        require(
            proc_stat::read_start_time(u32::try_from(raw)?) == Some(start) && !init.ended()?,
            "PID 1 exited or changed before acquiring its pidfd",
        )?;
        Ok(init)
    }

    fn command(&self, action: &str) -> Command {
        let mut command = Command::new(NOKD);
        command
            .args(["runtime-init", "pod-init", action, &self.id])
            .arg(&self.parent);
        command
    }

    fn call(&self, action: &str) -> Result<String> {
        let output = self.command(action).output()?;
        require(
            output.status.success(),
            format!("pod-init {action} for {}: {output:?}", self.leaf.display()),
        )?;
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn rejected(&self, action: &str, reason: &str) -> Result<()> {
        at(
            action,
            &self.leaf,
            rejected(self.command(action).output()?, reason),
        )
    }

    fn reject_recreate(&self) -> Result<()> {
        let (_caller, launcher) = UnixStream::pair()?;
        rejected(
            self.command("start")
                .stdin(Stdio::from(OwnedFd::from(launcher)))
                .output()?,
            "already has a journal",
        )
    }

    fn launch(&self) -> Result<(Child, UnixStream)> {
        let (controller, launcher) = UnixStream::pair()?;
        controller.set_read_timeout(Some(DEADLINE))?;
        let child = self
            .command("start")
            .current_dir(WORK)
            .env("NOK_POD_INIT_CANARY", "fixture")
            .stdin(Stdio::from(OwnedFd::from(launcher)))
            .spawn()?;
        Ok((child, controller))
    }

    fn start(&self) -> Result<(Child, UnixStream)> {
        let (child, mut controller) = self.launch()?;
        byte(&mut controller, b'R')?;
        Ok((child, controller))
    }

    fn commit(&self) -> Result<Init> {
        let (mut launcher, mut controller) = self.start()?;
        let init = self.init()?;
        controller.write_all(b"C")?;
        byte(&mut controller, b'K')?;
        require(launcher.wait()?.success(), "launcher failed after COMMIT")?;
        require(
            self.call("status")? == "ready",
            "committed generation is not ready",
        )?;
        Ok(init)
    }

    fn clean(&self, init: &Init) -> Result<()> {
        self.call("remove")?;
        init.collect()?;
        self.absent()
    }

    fn absent(&self) -> Result<()> {
        require(
            !self.leaf.try_exists()?
                && !self.pin().try_exists()?
                && !self.journal().try_exists()?
                && self.call("status")? == "absent",
            "pod-init left artifacts behind",
        )
    }
}

struct Init {
    pid: Pid,
    fd: OwnedFd,
}

impl Init {
    fn ended(&self) -> Result<bool> {
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
        match poll(&mut fds, Some(&zero)) {
            Ok(_) => Ok(fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP)),
            Err(rustix::io::Errno::INTR) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn collect(&self) -> Result<()> {
        wait("PID 1 did not exit", || self.ended())?;
        // A former launcher's child may already have been reaped. The
        // pidfd event above proves exit independently of parentage.
        match waitid(
            WaitId::PidFd(self.fd.as_fd()),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
        ) {
            Ok(_) | Err(rustix::io::Errno::CHILD) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn sandboxes() -> Sandboxes {
    Sandboxes::new(
        SANDBOX_DIR,
        Helper {
            program: NOKD.into(),
            args: vec!["runtime-init".into()],
        },
    )
}

pub fn run() -> Result<()> {
    sandboxes().prepare()?;
    fs::create_dir(WORK)?;
    cgroup::prepare_parents(Path::new(CGROUP_ROOT), &Path::new(PARENT).join("workload"))?;
    let parent = identity(fs::metadata(PARENT)?);
    let ordinary = Pod::new(10)?;
    require(
        ordinary.dir.metadata()?.mode() & 0o777 == 0o700
            && ordinary.dir.join("ns").metadata()?.mode() & 0o777 == 0o700
            && fs::read_dir(ordinary.dir.join("ns"))?.next().is_none(),
        "standard host/no-sharing sandbox permissions or namespace pins",
    )?;
    ordinary.absent()?;
    sandboxes().remove(&ordinary.id)?;

    let a = Pod::new(1)?;
    let b = Pod::new(2)?;
    let b_init = b.commit()?;
    let a_init = isolation(&a, &b)?;
    orphan(&a, a_init.pid)?;
    println!("runtime-check: pod-init isolation and orphan reaping ok");

    interrupted_handoffs()?;
    println!("runtime-check: pod-init interrupted handoffs ok");

    ownership(&a, &a_init, &b)?;
    external_death(&b, &b_init)?;
    require(
        identity(fs::metadata(PARENT)?) == parent,
        "Pod cgroup was replaced",
    )?;
    println!("runtime-check: pod-init ownership and cleanup retries ok");

    measure()?;
    Ok(())
}

fn isolation(a: &Pod, b: &Pod) -> Result<Init> {
    let canary = Path::new(WORK).join("host-only");
    fs::write(&canary, "fixture fd")?;
    let leaked = fcntl_dupfd_cloexec(File::open(&canary)?, 180)?;
    fcntl_setfd(&leaked, FdFlags::empty())?;
    let vault = fs::read_link(format!("/proc/self/fd/{}", std::env::var(ENV_FD)?))?;

    let (mut launcher, mut controller) = a.start()?;
    drop(leaked);
    let init = a.init()?;
    let pid = init.pid;
    let process = PathBuf::from(format!("/proc/{pid}"));
    let launcher_dir = PathBuf::from(format!("/proc/{}", launcher.id()));
    let status = fs::read_to_string(process.join("status"))?;
    for (field, expected) in [
        ("NSpid", format!("{pid} 1")),
        ("Uid", "65534 65534 65534 65534".to_owned()),
        ("Gid", "65534 65534 65534 65534".to_owned()),
        ("Groups", String::new()),
        ("CapInh", "0000000000000000".to_owned()),
        ("CapPrm", "0000000000000000".to_owned()),
        ("CapEff", "0000000000000000".to_owned()),
        ("CapBnd", "0000000000000000".to_owned()),
        ("CapAmb", "0000000000000000".to_owned()),
        ("NoNewPrivs", "1".to_owned()),
        ("Threads", "1".to_owned()),
    ] {
        require(
            status
                .lines()
                .filter_map(|line| line.split_once(':'))
                .any(|(name, value)| {
                    name == field
                        && value.split_whitespace().collect::<Vec<_>>().join(" ") == expected
                }),
            format!("unexpected process status field {field}"),
        )?;
    }
    require(
        a.journal().metadata()?.mode() & 0o777 == 0o600
            && identity(a.pin().metadata()?) == identity(process.join("ns/pid").metadata()?)
            && identity(a.pin().metadata()?) != identity(b.pin().metadata()?)
            && identity(a.pin().metadata()?) != identity(fs::metadata("/proc/self/ns/pid")?)
            && identity(process.join("ns/cgroup").metadata()?)
                != identity(fs::metadata("/proc/self/ns/cgroup")?),
        "PID or cgroup namespace identity or journal mode",
    )?;
    let root = process.join("root");
    let cwd = process.join("cwd");
    // proc reports the mounts visible from the child's root. It cannot
    // prove how the launcher made other mounts unreachable.
    let mounts = fs::read_to_string(process.join("mountinfo"))?;
    require(
        identity(root.metadata()?) == identity(cwd.metadata()?)
            && fs::read_dir(&root)?.next().is_none()
            && !root.join(canary.strip_prefix("/")?).try_exists()?
            && mounts.lines().count() == 1
            && mounts.contains(" - tmpfs tmpfs ")
            && mounts.split_whitespace().nth(5).is_some_and(|flags| {
                ["ro", "nosuid", "nodev", "noexec"]
                    .iter()
                    .all(|flag| flags.split(',').any(|value| value == *flag))
            })
            && fs::read_link(launcher_dir.join("cwd"))? == Path::new("/"),
        "child escaped the private root or launcher inherited the caller cwd",
    )?;
    for dir in [&launcher_dir, &process] {
        let files = descriptors(dir)?;
        let environment = fs::read(dir.join("environ"))?;
        require(
            !files.contains(&vault) && !files.contains(&canary) && environment.is_empty(),
            "launcher or PID 1 inherited a vault fd, private fd or environment",
        )?;
    }
    check_child_fds(&process, true)?;
    require(
        number(&a.leaf, "pids.current")? == 1,
        "launcher remains in the leaf",
    )?;
    a.rejected("stop", "sandbox lock")?;
    check_fixture(
        fixture("inspect-unprivileged")
            .arg(&process)
            .uid(65534)
            .gid(65534)
            .output()?,
    )?;

    controller.write_all(b"C")?;
    byte(&mut controller, b'K')?;
    require(launcher.wait()?.success(), "production launcher failed")?;
    require(
        a.call("status")? == "ready",
        "PID 1 did not outlive its launcher",
    )?;
    check_child_fds(&process, false)?;
    Ok(init)
}

fn descriptors(process: &Path) -> Result<Vec<PathBuf>> {
    fs::read_dir(process.join("fd"))?
        .map(|entry| Ok(fs::read_link(entry?.path())?))
        .collect()
}

fn check_child_fds(process: &Path, preparing: bool) -> Result<()> {
    for fd in ["0", "1", "2"] {
        require(
            fs::read_link(process.join("fd").join(fd))? == Path::new("/dev/null"),
            "PID 1 inherited stdio",
        )?;
    }
    let files = descriptors(process)?;
    let signals = files
        .iter()
        .filter(|path| *path == Path::new("anon_inode:[signalfd]"))
        .count();
    let sockets = files
        .iter()
        .filter(|path| path.to_string_lossy().starts_with("socket:["))
        .count();
    require(
        signals == 1 && sockets == usize::from(preparing) && files.len() == 4 + sockets,
        format!("unexpected PID 1 descriptors: {files:?}"),
    )
}

fn orphan(pod: &Pod, init: Pid) -> Result<()> {
    check_fixture(fixture("join").arg(pod.pin()).output()?)?;
    let path = Path::new(WORK).join("adopted");
    wait("orphan adoption", || Ok(path.try_exists()?))?;
    let orphan = pid(fs::read_to_string(path)?.trim().parse()?)?;
    let status = fs::read_to_string(format!("/proc/{orphan}/status"))?;
    require(
        status.lines().any(|line| {
            line.strip_prefix("PPid:")
                .is_some_and(|value| value.trim() == init.to_string())
        }),
        "orphan parent is not production PID 1",
    )?;
    let start = proc_stat::read_start_time(orphan.as_raw_nonzero().get() as u32)
        .ok_or("orphan vanished early")?;
    fs::write(Path::new(WORK).join("release"), [])?;
    wait("production PID 1 did not reap the orphan", || {
        Ok(proc_stat::read_start_time(orphan.as_raw_nonzero().get() as u32) != Some(start))
    })?;
    require(
        pod.call("status")? == "ready",
        "PID 1 died reaping an orphan",
    )
}

fn interrupted_handoffs() -> Result<()> {
    // Force the parent's PID budget to deny the child's fork before READY.
    let limited = Pod::new(9)?;
    let parent = Path::new(PARENT);
    let setting = parent.join("pids.max");
    let previous = fs::read(&setting)?;
    let denied = cgroup_event(parent, "pids.events", "max")?;
    fs::write(&setting, (number(parent, "pids.current")? + 1).to_string())?;
    let attempt = (|| {
        let (mut launcher, mut controller) = limited.launch()?;
        let ready = byte(&mut controller, b'R');
        require(
            ready.is_err() && !launcher.wait()?.success(),
            "parent PID limit did not abort launch",
        )?;
        require(
            cgroup_event(parent, "pids.events", "max")? > denied,
            "fork failure was not charged to the parent PID limit",
        )
    })();
    fs::write(setting, previous)?;
    attempt?;
    limited.absent()?;

    let eof = Pod::new(3)?;
    let (mut launcher, controller) = eof.start()?;
    let child = eof.init()?;
    drop(controller);
    require(!launcher.wait()?.success(), "pre-COMMIT EOF succeeded")?;
    eof.clean(&child)?;

    let timeout = Pod::new(4)?;
    let (mut launcher, _controller) = timeout.start()?;
    let child = timeout.init()?;
    require(
        !launcher.wait()?.success(),
        "missing COMMIT did not time out",
    )?;
    timeout.clean(&child)?;

    let interrupted = Pod::new(5)?;
    let (mut launcher, _controller) = interrupted.start()?;
    let child = interrupted.init()?;
    launcher.kill()?;
    launcher.wait()?;
    child.collect()?;
    require(
        interrupted.call("status")? == "preparing",
        "early launcher death published READY",
    )?;
    interrupted.clean(&child)?;

    let pending = Pod::new(6)?;
    let (mut launcher, mut controller) = pending.start()?;
    let child = pending.init()?;
    fs::write(pending.leaf.join("cgroup.freeze"), "1")?;
    wait("PID 1 freeze", || event(&pending.leaf, "frozen", 1))?;
    controller.write_all(b"C")?;
    wait("CommitPending journal", || {
        Ok(pending.record()?["phase"] == "commit_pending")
    })?;
    // Once the frozen child has a queued COMMIT, the launcher is waiting on
    // a socket read for its ACK. This pins down the interruption boundary.
    wait("launcher reading PID 1 ACK", || {
        launcher_receiving(launcher.id())
    })?;
    launcher.kill()?;
    launcher.wait()?;
    require(
        number(&pending.leaf, "pids.current")? == 1 && pending.call("status")? == "commit_pending",
        "unacknowledged COMMIT made a live child ready",
    )?;
    pending.reject_recreate()?;
    fs::write(pending.leaf.join("cgroup.freeze"), "0")?;
    wait("PID 1 did not continue after its ACK receiver died", || {
        Ok(check_child_fds(Path::new(&format!("/proc/{}", child.pid)), false).is_ok())
    })?;
    pending.clean(&child)?;

    let lost = Pod::new(7)?;
    let (mut launcher, mut controller) = lost.start()?;
    let child = lost.init()?;
    controller.write_all(b"C")?;
    drop(controller);
    require(
        !launcher.wait()?.success(),
        "lost COMMIT reply was delivered",
    )?;
    require(
        lost.call("status")? == "ready",
        "lost reply discarded a committed generation",
    )?;
    // Model interruption after the child ACK but before the final rename.
    let mut journal = lost.record()?;
    journal["phase"] = "commit_pending".into();
    write_atomic_private(&lost.journal(), &serde_json::to_vec(&journal)?)?;
    require(
        lost.call("status")? == "commit_pending",
        "pending journal returned ready after child ACK",
    )?;
    lost.clean(&child)
}

fn launcher_receiving(pid: u32) -> Result<bool> {
    let data = fs::read_to_string(format!("/proc/{pid}/syscall"))?;
    let mut args = data.split_whitespace();
    let syscall = args.next().and_then(|value| value.parse::<i64>().ok());
    if !matches!(syscall, Some(nix::libc::SYS_read | nix::libc::SYS_recvfrom)) {
        return Ok(false);
    }
    let fd = args
        .next()
        .and_then(|arg| arg.strip_prefix("0x"))
        .and_then(|arg| u32::from_str_radix(arg, 16).ok())
        .ok_or("missing syscall descriptor")?;
    Ok(fs::read_link(format!("/proc/{pid}/fd/{fd}"))?
        .to_string_lossy()
        .starts_with("socket:["))
}

fn ownership(a: &Pod, a_init: &Init, b: &Pod) -> Result<()> {
    let journal = a.record()?;
    let original = serde_json::to_vec(&journal)?;
    let pin = identity(a.pin().metadata()?);
    let leaf = identity(a.leaf.metadata()?);
    let backup = a.dir.join("journal.saved");
    at(
        "move journal aside",
        &a.journal(),
        fs::rename(a.journal(), &backup),
    )?;
    a.rejected("remove", "without a journal")?;
    at(
        "restore journal",
        &a.journal(),
        fs::rename(backup, a.journal()),
    )?;

    write_atomic_private(&a.journal(), b"{")?;
    a.rejected("remove", "EOF")?;
    let mut stale = journal.clone();
    stale["process"]["start"] =
        (stale["process"]["start"].as_u64().ok_or("missing start")? + 1).into();
    write_atomic_private(&a.journal(), &serde_json::to_vec(&stale)?)?;
    a.rejected("remove", "start time changed")?;

    let mut wrong_leaf = journal.clone();
    wrong_leaf["leaf"]["ino"] = (leaf.1 + 1).into();
    write_atomic_private(&a.journal(), &serde_json::to_vec(&wrong_leaf)?)?;
    a.rejected("remove", "leaf identity")?;
    write_atomic_private(&a.journal(), &original)?;

    let mut overlap = Command::new(NOKD);
    overlap.args([
        "runtime-init",
        "pod-init",
        "remove",
        &a.id,
        "/sys/fs/cgroup/nok/fixture",
    ]);
    rejected(overlap.output()?, "container sweep subtree")?;
    require(
        Sandboxes::system().remove(&a.id).is_err(),
        "ordinary sandbox removal bypassed pod-init ownership",
    )?;

    replaced_cgroups()?;

    at(
        "stack foreign pin with bind mount",
        &a.pin(),
        rustix::mount::mount_bind(b.pin(), a.pin()),
    )?;
    a.rejected("remove", "pin identity changed")?;
    require(
        identity(a.pin().metadata()?) == identity(b.pin().metadata()?),
        "foreign pin was unmounted",
    )?;
    at(
        "unmount the stacked foreign pin",
        &a.pin(),
        rustix::mount::unmount(a.pin(), UnmountFlags::empty()),
    )?;
    require(
        identity(a.pin().metadata()?) == pin
            && identity(a.leaf.metadata()?) == leaf
            && a.call("status")? == "ready"
            && b.call("status")? == "ready",
        "rejected cleanup affected a generation",
    )?;

    let mut extra = fixture("idle").spawn()?;
    let procs = a.leaf.join("cgroup.procs");
    at(
        "attach unexpected task",
        &procs,
        fs::write(&procs, extra.id().to_string()),
    )?;
    a.rejected("remove", "unexpected tasks")?;
    require(
        extra.try_wait()?.is_none(),
        "unexpected cgroup member was killed",
    )?;
    extra.kill()?;
    extra.wait()?;
    require(a.call("status")? == "ready", "refusal signalled PID 1")?;

    a.call("stop")?;
    a_init.collect()?;
    require(a.call("status")? == "stopping", "stop lost the journal")?;
    let nested = a.leaf.join("unexpected");
    at(
        "mkdir unexpected descendant",
        &nested,
        fs::create_dir(&nested),
    )?;
    a.rejected("remove", "descendant cgroup")?;
    require(
        a.journal().try_exists()? && identity(a.pin().metadata()?) == pin,
        "failed cleanup removed state or pin",
    )?;
    at(
        "rmdir unexpected descendant",
        &nested,
        fs::remove_dir(&nested),
    )?;
    // Simulate interruption after unmount and before removing the placeholder.
    at(
        "unmount owned pin before interrupted cleanup",
        &a.pin(),
        rustix::mount::unmount(a.pin(), UnmountFlags::empty()),
    )?;
    a.clean(a_init)?;
    require(
        b.call("status")? == "ready",
        "cleanup reached another generation",
    )?;

    let ambiguous = Pod::new(8)?;
    at(
        "mkdir unrecorded leaf",
        &ambiguous.leaf,
        fs::create_dir(&ambiguous.leaf),
    )?;
    let mut preparing = journal;
    preparing["generation"] = ambiguous.id.clone().into();
    preparing["phase"] = "preparing".into();
    preparing["sandbox_identity"] = json_identity(ambiguous.dir.metadata()?);
    preparing["ns_identity"] = json_identity(ambiguous.dir.join("ns").metadata()?);
    preparing["leaf"] = Value::Null;
    preparing["placeholder"] = Value::Null;
    preparing["process"] = Value::Null;
    write_atomic_private(&ambiguous.journal(), &serde_json::to_vec(&preparing)?)?;
    ambiguous.rejected("remove", "leaf identity is missing")?;
    require(
        ambiguous.leaf.try_exists()? && ambiguous.journal().try_exists()?,
        "ambiguous leaf or journal was deleted",
    )?;
    // The fixture created that directory and can remove it itself.
    at(
        "rmdir fixture-owned unrecorded leaf",
        &ambiguous.leaf,
        fs::remove_dir(&ambiguous.leaf),
    )?;
    at(
        "create unrecorded pin file",
        &ambiguous.pin(),
        File::create(ambiguous.pin()),
    )?;
    ambiguous.rejected("remove", "pin identity changed")?;
    require(
        ambiguous.pin().try_exists()? && ambiguous.journal().try_exists()?,
        "ambiguous pin or journal was deleted",
    )?;
    at(
        "unlink fixture-owned unrecorded pin file",
        &ambiguous.pin(),
        fs::remove_file(ambiguous.pin()),
    )?;
    ambiguous.call("remove")?;
    ambiguous.absent()
}

fn replaced_cgroups() -> Result<()> {
    // Cgroup v2 supports rmdir/mkdir of empty nodes. Keep A and B on
    // their original paths while exercising two real, stopped generations.
    let parent = Path::new(CGROUP_ROOT).join("pod-init-ownership-fixture");
    at(
        "prepare replacement-test cgroup parent",
        &parent,
        cgroup::prepare_parents(Path::new(CGROUP_ROOT), &parent.join("probe")),
    )?;

    let leaf_probe = Pod::new_in(11, &parent)?;
    let init = leaf_probe.commit()?;
    leaf_probe.call("stop")?;
    init.collect()?;
    reject_replacement(&leaf_probe, &leaf_probe.leaf, "leaf identity")?;
    at(
        "rmdir fixture-owned replacement leaf",
        &leaf_probe.leaf,
        fs::remove_dir(&leaf_probe.leaf),
    )?;
    leaf_probe.clean(&init)?;
    sandboxes().remove(&leaf_probe.id)?;

    let parent_probe = Pod::new_in(12, &parent)?;
    let init = parent_probe.commit()?;
    parent_probe.call("stop")?;
    init.collect()?;
    at(
        "rmdir stopped probe leaf before replacing its parent",
        &parent_probe.leaf,
        fs::remove_dir(&parent_probe.leaf),
    )?;
    reject_replacement(&parent_probe, &parent, "parent identity changed")?;

    // The old parent inode cannot be restored. Release only this fixture's
    // own objects after confirming that production preserved them.
    let pin = parent_probe.pin();
    at(
        "unmount fixture-owned pin",
        &pin,
        rustix::mount::unmount(&pin, UnmountFlags::empty()),
    )?;
    at("unlink fixture-owned pin file", &pin, fs::remove_file(&pin))?;
    let journal = parent_probe.journal();
    at(
        "unlink fixture-owned stale journal",
        &journal,
        fs::remove_file(&journal),
    )?;
    at(
        "rmdir fixture-owned replacement parent",
        &parent,
        fs::remove_dir(&parent),
    )?;
    sandboxes().remove(&parent_probe.id)?;
    Ok(())
}

fn reject_replacement(probe: &Pod, path: &Path, reason: &str) -> Result<()> {
    let pin = probe.pin();
    let journal = probe.journal();
    let pinned = identity(at("stat probe pin", &pin, pin.metadata())?);
    let saved = at("read probe journal", &journal, fs::read(&journal))?;
    let original = at("open original cgroup", path, File::open(path))?;
    let previous = identity(at("fstat original cgroup", path, original.metadata())?);
    require(
        event(path, "populated", 0)?,
        format!("cgroup {} is populated before replacement", path.display()),
    )?;
    at("rmdir original empty cgroup", path, fs::remove_dir(path))?;
    at("mkdir replacement cgroup", path, fs::create_dir(path))?;
    let replacement = identity(at("stat replacement cgroup", path, path.metadata())?);
    require(
        replacement != previous,
        format!("cgroup {} did not acquire a new identity", path.display()),
    )?;

    probe.rejected("remove", reason)?;
    require(
        identity(at(
            "stat refused replacement cgroup",
            path,
            path.metadata(),
        )?) == replacement
            && identity(at("stat preserved probe pin", &pin, pin.metadata())?) == pinned
            && at("read preserved probe journal", &journal, fs::read(&journal))? == saved,
        format!(
            "refused cleanup changed {} or the probe's pin and journal",
            path.display()
        ),
    )
}

fn at<T>(
    operation: &str,
    path: &Path,
    result: std::result::Result<T, impl std::fmt::Display>,
) -> Result<T> {
    result.map_err(|error| format!("{operation} {}: {error}", path.display()).into())
}

fn external_death(pod: &Pod, init: &Init) -> Result<()> {
    pidfd_send_signal(&init.fd, Signal::KILL)?;
    init.collect()?;
    require(
        pod.call("status")? == "dead",
        "external PID 1 death still appears ready",
    )?;
    pod.reject_recreate()?;
    pod.clean(init)
}

fn measure() -> Result<()> {
    let mut memory = Vec::new();
    let mut pids = Vec::new();
    for round in 0..30 {
        let pod = Pod::new(100 + round)?;
        let child = pod.commit()?;
        require(
            number(&pod.leaf, "pids.current")? == 1
                && number(&pod.leaf, "pids.max")? == 2
                && number(&pod.leaf, "memory.max")? == 16 * 1024 * 1024,
            "pod-init candidate limits or steady-state PID count changed",
        )?;
        pod.call("stop")?;
        require(
            event_in(&pod.leaf, "memory.events", "oom", 0)?
                && event_in(&pod.leaf, "memory.events", "oom_kill", 0)?,
            "pod-init leaf reached OOM",
        )?;
        let peak = number(&pod.leaf, "memory.peak")?;
        let tasks = number(&pod.leaf, "pids.peak")?;
        require(
            peak > 0 && tasks == 2,
            "missing measured startup charges or task peak",
        )?;
        memory.push(peak);
        pids.push(tasks);
        pod.clean(&child)?;
        sandboxes().remove(&pod.id)?;
    }
    memory.sort_unstable();
    println!(
        "runtime-check: pod-init candidates rounds=30 memory.peak_bytes min={} p50={} p95={} max={} pids.peak={} steady=1 oom=0",
        memory[0], memory[14], memory[28], memory[29], pids[0],
    );
    Ok(())
}

pub fn subprocess(args: &[String]) -> Result<()> {
    match args {
        [mode, pin] if mode == "join" => {
            move_into_link_name_space(
                File::open(pin)?.as_fd(),
                Some(LinkNameSpaceType::ProcessID),
            )?;
            check_fixture(fixture("branch").output()?)
        }
        [mode] if mode == "branch" => {
            drop(
                fixture("orphan")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?,
            );
            Ok(())
        }
        [mode] if mode == "orphan" => {
            wait("adoption by PID 1", || Ok(getppid() == Some(Pid::INIT)))?;
            let host_pid = fs::read_link("/proc/self")?;
            fs::write(
                Path::new(WORK).join("adopted"),
                host_pid.as_os_str().as_encoded_bytes(),
            )?;
            wait("release orphan", || {
                Ok(Path::new(WORK).join("release").try_exists()?)
            })
        }
        [mode, process] if mode == "inspect-unprivileged" => {
            let error = fs::read_link(Path::new(process).join("root"))
                .expect_err("the same unprivileged UID can inspect non-dumpable PID 1");
            require(
                error.kind() == std::io::ErrorKind::PermissionDenied,
                format!("unprivileged proc inspection: {error}"),
            )
        }
        [mode] if mode == "idle" => loop {
            std::thread::park();
        },
        _ => Err("invalid pod-init fixture command".into()),
    }
}

fn fixture(mode: &str) -> Command {
    let mut command = Command::new(FIXTURE);
    command.args(["pod-init-fixture", mode]).env_clear();
    command
}

fn check_fixture(output: Output) -> Result<()> {
    require(
        output.status.success(),
        format!("fixture child: {output:?}"),
    )
}

fn rejected(output: Output, reason: &str) -> Result<()> {
    require(
        !output.status.success() && String::from_utf8_lossy(&output.stderr).contains(reason),
        format!("wanted rejection {reason:?}, got {output:?}"),
    )
}

fn number(path: &Path, file: &str) -> Result<u64> {
    Ok(fs::read_to_string(path.join(file))?.trim().parse()?)
}

fn cgroup_event(path: &Path, file: &str, key: &str) -> Result<u64> {
    let data = fs::read_to_string(path.join(file))?;
    let value = data
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(name, value)| (name == key).then_some(value))
        .ok_or("missing cgroup event")?;
    Ok(value.parse()?)
}

fn event_in(path: &Path, file: &str, key: &str, value: u32) -> Result<bool> {
    Ok(cgroup_event(path, file, key)? == u64::from(value))
}

fn event(path: &Path, key: &str, value: u32) -> Result<bool> {
    event_in(path, "cgroup.events", key, value)
}

fn identity(meta: Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn json_identity(meta: Metadata) -> Value {
    let (dev, ino) = identity(meta);
    serde_json::json!({ "dev": dev, "ino": ino })
}

fn pid(raw: u64) -> Result<Pid> {
    Pid::from_raw(i32::try_from(raw)?).ok_or_else(|| "invalid host PID".into())
}

fn byte(stream: &mut UnixStream, expected: u8) -> Result<()> {
    let mut value = [0];
    stream.read_exact(&mut value)?;
    require(
        value == [expected],
        format!("unexpected handoff byte {value:?}"),
    )
}

fn wait(why: &str, mut condition: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if condition()? {
            return Ok(());
        }
        require(Instant::now() < deadline, why)?;
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn require(ok: bool, why: impl Into<String>) -> Result<()> {
    if ok { Ok(()) } else { Err(why.into().into()) }
}
