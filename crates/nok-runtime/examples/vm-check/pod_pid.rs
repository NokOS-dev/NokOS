//! PID namespace probe for the runtime VM boot. All subprocess modes live
//! here so the production runtime-init and CRI paths are outside the probe.

use std::error::Error;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use nix::sched::{CloneFlags, unshare};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nok_common::init_proto::{Ended, ProcessId};
use nok_common::{fs::write_atomic, proc_stat};
use nok_runtime::vault::VaultClient;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};
use rustix::process::{Pid, PidfdFlags, Signal, getpid, getppid, pidfd_open, pidfd_send_signal};
use rustix::thread::{LinkNameSpaceType, move_into_link_name_space};
use serde::{Deserialize, Serialize};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const ROOT: &str = "/run/runtime-check/pod-pid";
const PROBE: &str = "/usr/bin/runtime-check";
const TIMEOUT: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(10);
const ORPHAN_EXIT: i32 = 42;

#[derive(Serialize, Deserialize)]
struct Identity {
    pid: u32,
    start: u64,
    namespace: (u64, u64),
}

impl Identity {
    fn capture(pid: u32) -> Result<Self> {
        Ok(Self {
            pid,
            start: proc_stat::read_start_time(pid).ok_or("missing start time")?,
            namespace: namespace_id(format!("/proc/{pid}/ns/pid"))?,
        })
    }

    fn reopen(&self) -> Result<OwnedFd> {
        let pid = i32::try_from(self.pid)?;
        let fd = pidfd_open(
            Pid::from_raw(pid).ok_or("invalid PID")?,
            PidfdFlags::empty(),
        )?;
        require(
            proc_stat::read_start_time(self.pid) == Some(self.start)
                && namespace_id(format!("/proc/{pid}/ns/pid"))? == self.namespace
                && !exited(&fd, 0)?,
            format!("stale process identity for {pid}"),
        )?;
        Ok(fd)
    }
}

/// Called by the fixture before its existing self-SIGKILL and restart.
pub fn before_restart() -> Result<()> {
    fs::create_dir(ROOT)?;
    fs::set_permissions(ROOT, fs::Permissions::from_mode(0o700))?;
    rustix::mount::mount_bind(ROOT, ROOT)?;
    rustix::mount::mount_change(ROOT, MountPropagationFlags::PRIVATE)?;
    let a = pod("a");
    let b = pod("b");
    let init_a = start_init(&a)?;
    let init_b = start_init(&b)?;
    require(
        init_a.namespace != init_b.namespace
            && init_a.namespace != namespace_id("/proc/self/ns/pid")?
            && init_b.namespace != namespace_id("/proc/self/ns/pid")?,
        "PID namespaces must differ from each other and the VM's initial namespace",
    )?;
    println!("runtime-check: pod PID init and pins ok");

    check(command("join", &a).arg("hold").status()?, "join holder")?;
    wait_file(&a.join("inner-hold"))?;
    let holder = Identity::capture(read_pid(&a.join("hold-pid"))?)?;
    require(
        holder.namespace == init_a.namespace,
        "holder joined wrong namespace",
    )?;
    save(&a.join("holder"), &holder)?;
    check(command("join", &a).arg("peer").status()?, "probe peer")?;
    check(command("join", &b).arg("peer").status()?, "probe sibling")?;
    println!("runtime-check: pod PID join and isolation ok");

    let adopted = a.join("adopted");
    wait_file(&adopted)?;
    fs::write(a.join("release"), [])?;
    let reaped = a.join("reaped");
    wait_file(&reaped)?;
    require(
        read_pid(&adopted)? == read_pid(&reaped)?,
        "PID 1 reaped a different child",
    )?;
    println!("runtime-check: pod PID orphan reaped ok");
    Ok(())
}

/// The fixture has restarted. Reopen only recorded identities and verify
/// that a retained namespace object cannot launch a child after PID 1 dies.
pub fn after_restart(vault: &mut VaultClient) -> Result<()> {
    let a = pod("a");
    let b = pod("b");
    let init_a = read_init(&a)?;
    let init_b = read_init(&b)?;
    let init_a_fd = init_a.reopen()?;
    let init_b_fd = init_b.reopen()?;
    let mut stale = load(&a.join("holder"))?;
    let holder_fd = stale.reopen()?;
    stale.start = stale.start.wrapping_add(1);
    require(stale.reopen().is_err(), "accepted a stale start time")?;
    check(
        command("join", &a).arg("peer").status()?,
        "join after restart",
    )?;
    println!("runtime-check: pod PID restart identity ok");

    terminate(&init_a_fd)?;
    let process = ProcessId {
        pid: init_a.pid,
        start_time: init_a.start,
    };
    wait_for("PID 1 exit record from nok-init", || {
        Ok(vault
            .exits()?
            .iter()
            .any(|r| r.process == process && r.ended == Ended::Signal(9)))
    })?;
    vault.ack_exits(&[process])?;
    require(exited(&holder_fd, 5)?, "holder survived losing PID 1")?;
    require(!exited(&init_b_fd, 0)?, "sibling PID 1 also exited")?;
    require(
        namespace_id(a.join("pid"))? == init_a.namespace,
        "pin disappeared when PID 1 exited",
    )?;
    check(command("join", &a).arg("dead").status()?, "probe dead pin")?;
    terminate(&init_b_fd)?;
    for dir in [&a, &b] {
        rustix::mount::unmount(dir.join("pid"), UnmountFlags::empty())?;
    }
    rustix::mount::unmount(ROOT, UnmountFlags::empty())?;
    fs::remove_dir_all(ROOT)?;
    require(
        !Path::new(ROOT).try_exists()?,
        "probe directory still exists",
    )?;
    println!("runtime-check: pod PID exit and cleanup ok");
    Ok(())
}

pub fn subprocess(args: &[String]) -> Result<i32> {
    let [mode, pod, rest @ ..] = args else {
        return Err("missing PID probe mode or namespace".into());
    };
    let dir = Path::new(pod);
    match (mode.as_str(), rest) {
        ("launch", []) => {
            unshare(CloneFlags::CLONE_NEWPID)?;
            launch(dir, "init")
        }
        ("init", []) => init(dir),
        ("join", [member]) => join(dir, member),
        ("hold", []) => hold(dir),
        ("peer", []) => peer(dir),
        ("branch", []) => {
            // This parent exits while its child is still alive.
            drop(command("orphan", dir).spawn()?);
            Ok(0)
        }
        ("orphan", []) => {
            wait_for("orphan adopted by PID 1", || {
                Ok(getppid() == Some(Pid::INIT))
            })?;
            write_atomic(&dir.join("adopted"), getpid().to_string().as_bytes())?;
            wait_file(&dir.join("release"))?;
            Ok(ORPHAN_EXIT)
        }
        _ => Err("unexpected PID probe mode".into()),
    }
}

fn pod(name: &str) -> PathBuf {
    Path::new(ROOT).join(name)
}

fn command(mode: &str, dir: &Path) -> Command {
    let mut command = Command::new(PROBE);
    command.args(["pod-pid", mode]).arg(dir);
    command
}

fn launch(dir: &Path, mode: &str) -> Result<i32> {
    // Keep the launcher in the initial PID namespace long enough to record
    // the new child's outer PID. The fixture's subreaper then adopts it.
    let child = command(mode, dir).spawn()?;
    fs::write(dir.join(format!("{mode}-pid")), child.id().to_string())?;
    Ok(0)
}

fn start_init(dir: &Path) -> Result<Identity> {
    fs::create_dir(dir)?;
    check(command("launch", dir).status()?, "launch PID 1")?;
    wait_file(&dir.join("ready"))?;
    let pid = read_pid(&dir.join("init-pid"))?;
    let pin = dir.join("pid");
    File::create(&pin)?;
    rustix::mount::mount_bind(format!("/proc/{pid}/ns/pid"), &pin)?;
    let identity = Identity::capture(pid)?;
    save(&dir.join("identity"), &identity)?;
    read_init(dir)
}

fn read_init(dir: &Path) -> Result<Identity> {
    let id = load(&dir.join("identity"))?;
    require(
        namespace_id(dir.join("pid"))? == id.namespace,
        "wrong nsfs pin",
    )?;
    Ok(id)
}

fn init(dir: &Path) -> Result<i32> {
    mount_proc()?;
    require(
        getpid() == Pid::INIT
            && namespace_id("/proc/1/ns/pid")? == namespace_id("/proc/self/ns/pid")?,
        "init is not PID 1 in its own procfs",
    )?;
    File::create(dir.join("ready"))?;
    loop {
        match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(pid, ORPHAN_EXIT)) => {
                write_atomic(&dir.join("reaped"), pid.to_string().as_bytes())?;
            }
            Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::ECHILD) => std::thread::sleep(TICK),
            Ok(_) | Err(nix::errno::Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn join(dir: &Path, member: &str) -> Result<i32> {
    let before = getpid();
    let current = namespace_id("/proc/self/ns/pid")?;
    let pin = File::open(dir.join("pid"))?;
    move_into_link_name_space(pin.as_fd(), Some(LinkNameSpaceType::ProcessID))?;
    let path = "/proc/self/ns/pid_for_children";
    require(
        getpid() == before && namespace_id("/proc/self/ns/pid")? == current,
        "setns(PID) changed the caller's current PID namespace",
    )?;
    // The children link may be unavailable once the target's init has died.
    if member == "dead" {
        let spawn = command("peer", dir).spawn();
        return match spawn {
            Err(e) if e.raw_os_error() == Some(nix::errno::Errno::ENOMEM as i32) => Ok(0),
            Err(e) => Err(e.into()),
            Ok(mut child) => {
                child.wait()?;
                Err("spawn into dead PID namespace succeeded".into())
            }
        };
    }
    require(
        namespace_id(path)? == namespace_id(dir.join("pid"))?,
        "setns(PID) did not select the pinned namespace for children",
    )?;
    if member == "hold" {
        return launch(dir, member);
    }
    check(command(member, dir).status()?, "run joined process")?;
    Ok(0)
}

fn mount_proc() -> Result<()> {
    unshare(CloneFlags::CLONE_NEWNS)?;
    rustix::mount::mount_change(
        "/",
        MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
    )?;
    rustix::mount::mount(
        "proc",
        "/proc",
        "proc",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        None,
    )?;
    Ok(())
}

fn hold(dir: &Path) -> Result<i32> {
    mount_proc()?;
    check(command("branch", dir).status()?, "create orphan")?;
    write_atomic(&dir.join("inner-hold"), getpid().to_string().as_bytes())?;
    loop {
        std::thread::sleep(TIMEOUT);
    }
}

fn peer(dir: &Path) -> Result<i32> {
    mount_proc()?;
    let a = pod("a");
    let local = namespace_id("/proc/self/ns/pid")?;
    require(
        getpid() != Pid::INIT
            && getppid().is_none()
            && namespace_id("/proc/1/ns/pid")? == local
            && local == namespace_id(dir.join("pid"))?,
        "joined peer has the wrong PID or procfs",
    )?;
    let inner = read_pid(&a.join("inner-hold"))?;
    let cmdline = fs::read(format!("/proc/{inner}/cmdline"));
    let expected = format!("{PROBE}\0pod-pid\0hold\0{}\0", a.display());
    match cmdline {
        Ok(args) => require(
            (args == expected.as_bytes()) == (dir == a),
            "unexpected holder visibility",
        )?,
        Err(e) if e.kind() == io::ErrorKind::NotFound && dir != a => {}
        Err(e) => return Err(e.into()),
    }
    let other = if dir == a { pod("b") } else { a };
    let pin = File::open(other.join("pid"))?;
    require(
        move_into_link_name_space(pin.as_fd(), Some(LinkNameSpaceType::ProcessID))
            == Err(rustix::io::Errno::INVAL),
        "setns accepted a sibling PID namespace",
    )?;
    Ok(0)
}

fn read_pid(path: &Path) -> Result<u32> {
    Ok(fs::read_to_string(path)?.parse()?)
}

fn namespace_id(path: impl AsRef<Path>) -> Result<(u64, u64)> {
    let meta = fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

fn save(path: &Path, id: &Identity) -> Result<()> {
    write_atomic(path, &serde_json::to_vec(id)?)?;
    Ok(())
}

fn load(path: &Path) -> Result<Identity> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn exited(fd: &OwnedFd, seconds: i64) -> Result<bool> {
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: seconds,
        tv_nsec: 0,
    };
    poll(&mut fds, Some(&timeout))?;
    Ok(fds[0].revents().contains(PollFlags::IN))
}

fn terminate(fd: &OwnedFd) -> Result<()> {
    pidfd_send_signal(fd, Signal::KILL)?;
    require(exited(fd, 5)?, "PID 1 did not exit")
}

fn wait_file(path: &Path) -> Result<()> {
    wait_for(&format!("wait for {}", path.display()), || {
        Ok(path.try_exists()?)
    })
}

fn wait_for(what: &str, mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if ready()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(what.to_owned().into());
        }
        std::thread::sleep(TICK);
    }
}

fn require(ok: bool, why: impl Into<String>) -> Result<()> {
    if ok { Ok(()) } else { Err(why.into().into()) }
}

fn check(status: ExitStatus, what: &str) -> Result<()> {
    require(status.success(), format!("{what}: {status}"))
}
