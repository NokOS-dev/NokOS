//! Candidate B: our own runtime, only what Phase 2 needs.
//!
//! nokd never forks into Rust code. It starts a fresh copy of itself
//! (`nokd proto-init`, a single-threaded process) with `std::process::Command`;
//! that helper joins the cgroup, unshares the namespaces and forks the
//! container's init, which sets up the mounts, waits for start, drops
//! capabilities, sets seccomp and execs the payload. The helper exits once the
//! init is ready, so the init becomes a child of nokd (a subreaper).

use std::fs;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};
use rustix::process::Pid;
use rustix::thread::{CapabilitySet, CapabilitySets, UnshareFlags};

use super::{CGROUP, KEEP, PAYLOAD, ROOTFS, Request};

pub const NAME: &str = "B (own code: rustix + seccompiler)";

#[derive(Debug)]
pub struct Created {
    pid: Pid,
    start: Option<OwnedFd>,
}

pub fn create(request: Request) -> Result<Created> {
    let cgroup = format!("{CGROUP}/{}", request.id);
    fs::create_dir_all(&cgroup)?;
    fs::write(
        format!("{cgroup}/memory.max"),
        request.memory_max.to_string(),
    )?;
    // Absent without swap.
    let _ = fs::write(format!("{cgroup}/memory.swap.max"), "0");
    fs::write(format!("{cgroup}/pids.max"), request.pids_max.to_string())?;
    fs::write(
        format!("{cgroup}/cpu.max"),
        format!("{} 100000", request.cpu_quota),
    )?;
    let (start_read, start_write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let status = Command::new("/proc/self/exe")
        .args(["proto-init", &request.id, request.mode])
        .stdin(Stdio::from(start_read))
        .stdout(Stdio::from(request.stdout))
        .stderr(Stdio::from(request.stderr))
        .status()
        .context("start the helper")?;
    if !status.success() {
        bail!("helper failed: {status}");
    }
    let procs = fs::read_to_string(format!("{cgroup}/cgroup.procs"))?;
    let pid: i32 = procs
        .split_whitespace()
        .next()
        .context("no process in the cgroup")?
        .parse()?;
    Ok(Created {
        pid: Pid::from_raw(pid).context("pid 0")?,
        start: Some(start_write),
    })
}

pub fn start(created: &mut Created) -> Result<Pid> {
    let start = created.start.take().context("started twice")?;
    rustix::io::write(&start, b"s")?;
    Ok(created.pid)
}

pub fn remove(_created: Created) {}

/// `nokd proto-init <id> <mode>`: the helper, single-threaded.
pub fn helper(id: &str, mode: &str) -> ! {
    let code = match run_helper(id, mode) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("proto-init: {e:#}");
            1
        }
    };
    std::process::exit(code)
}

fn run_helper(id: &str, mode: &str) -> Result<i32> {
    fs::write(format!("{CGROUP}/{id}/cgroup.procs"), "0").context("join the cgroup")?;
    let flags = UnshareFlags::NEWNS
        | UnshareFlags::NEWUTS
        | UnshareFlags::NEWIPC
        | UnshareFlags::NEWNET
        | UnshareFlags::NEWPID
        | UnshareFlags::NEWCGROUP;
    // SAFETY: no FILES flag, and this process has one thread.
    unsafe { rustix::thread::unshare_unsafe(flags) }.context("unshare")?;
    let (ready_read, ready_write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    // SAFETY: this process has one thread (a fresh exec of nokd that has not
    // started any), so the child may run any code.
    match unsafe { nix::unistd::fork() }.context("fork")? {
        nix::unistd::ForkResult::Child => {
            drop(ready_read);
            let e = container_init(id, mode, ready_write);
            eprintln!("proto-init: container: {e:#}");
            std::process::exit(1);
        }
        nix::unistd::ForkResult::Parent { child } => {
            drop(ready_write);
            let mut byte = [0u8; 1];
            let n = fs::File::from(ready_read).read(&mut byte)?;
            if n == 1 && byte[0] == b'r' {
                Ok(0)
            } else {
                let _ = nix::sys::wait::waitpid(child, None);
                Ok(1)
            }
        }
    }
}

/// PID 1 of the container. Returns only on failure.
fn container_init(id: &str, mode: &str, ready: OwnedFd) -> anyhow::Error {
    match setup(id, ready) {
        Err(e) => e,
        Ok(()) => {
            let error = Command::new(PAYLOAD)
                .args(["proto-payload", mode])
                .env_clear()
                .env("PATH", "/")
                .stdin(Stdio::null())
                .exec();
            anyhow::Error::from(error).context("exec")
        }
    }
}

fn setup(id: &str, ready: OwnedFd) -> Result<()> {
    use rustix::mount::{mount, mount_bind, mount_change, mount_remount, unmount};
    let root = Path::new(ROOTFS);
    mount_change(
        "/",
        MountPropagationFlags::REC | MountPropagationFlags::PRIVATE,
    )
    .context("make / private")?;
    mount_bind(root, root).context("bind the root")?;
    let nodev = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
    mount("proc", root.join("proc"), "proc", nodev, None).context("proc")?;
    mount(
        "tmpfs",
        root.join("dev"),
        "tmpfs",
        MountFlags::NOSUID | MountFlags::STRICTATIME,
        c"mode=755,size=65536k",
    )
    .context("dev")?;
    for dev in ["null", "zero", "full", "random", "urandom"] {
        let target = root.join("dev").join(dev);
        fs::write(&target, "")?;
        mount_bind(Path::new("/dev").join(dev), &target).with_context(|| dev.to_owned())?;
    }
    mount(
        "tmpfs",
        root.join("tmp"),
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        None,
    )
    .context("tmp")?;
    // Masked and read-only paths.
    mount_bind("/dev/null", root.join("proc/kmsg")).context("mask /proc/kmsg")?;
    let proc_sys = root.join("proc/sys");
    mount_bind(&proc_sys, &proc_sys).context("bind /proc/sys")?;
    mount_remount(&proc_sys, MountFlags::BIND | MountFlags::RDONLY | nodev, "")
        .context("/proc/sys read-only")?;
    // pivot_root(".", ".") stacks the old root on the new one.
    std::env::set_current_dir(root)?;
    rustix::process::pivot_root(".", ".").context("pivot_root")?;
    unmount(".", UnmountFlags::DETACH).context("detach the old root")?;
    std::env::set_current_dir("/")?;
    mount_remount("/", MountFlags::BIND | MountFlags::RDONLY, "").context("root read-only")?;
    rustix::system::sethostname(id.as_bytes()).context("host name")?;

    // Ready; wait for start on stdin.
    fs::File::from(ready).write_all(b"r")?;
    let mut byte = [0u8; 1];
    if std::io::stdin().read(&mut byte)? != 1 {
        bail!("never started");
    }

    for cap in CapabilitySet::all().iter() {
        if !KEEP.contains(cap) {
            // Unknown to this kernel: nothing to remove.
            let _ = rustix::thread::remove_capability_from_bounding_set(cap);
        }
    }
    rustix::thread::set_capabilities(
        None,
        CapabilitySets {
            effective: KEEP,
            permitted: KEEP,
            inheritable: KEEP,
        },
    )
    .context("capabilities")?;
    rustix::thread::set_no_new_privs(true).context("no_new_privs")?;
    let filter = super::seccomp_filter()?;
    seccompiler::apply_filter(&filter).context("seccomp")?;
    Ok(())
}
