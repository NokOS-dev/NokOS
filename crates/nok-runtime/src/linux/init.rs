//! The container's first process, forked by the helper in the new namespaces.
//!
//! Paths inside the container's root are resolved with `openat2` and
//! `RESOLVE_IN_ROOT`, and mounted on through `/proc/self/fd`, so a symlink in
//! the root file system cannot send a mount outside of it.

use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{Mode, OFlags, ResolveFlags};
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};

use super::apparmor::Transition;
use super::{ERROR, FIFO};
use crate::capability;
use crate::config::{Capabilities, Config, Mount, MountOptions, Propagation, resolve_executable};
use crate::seccomp;

mod recursive_read_only;

/// Host devices bound into the container's `/dev`.
const DEVICES: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];

/// Runs the container's process and never returns. On failure it writes the
/// reason to the `error` file and exits: 1 before the start, 127 if exec
/// fails.
pub fn run(dir: &Path, config: &Config, ready: OwnedFd) -> ! {
    // Opened before pivot_root hides the host.
    let mut error = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join(ERROR))
        .ok();
    let mut fail = |reason: String, code: i32| -> ! {
        if let Some(file) = error.as_mut() {
            let _ = file.write_all(reason.as_bytes());
        }
        std::process::exit(code)
    };
    let transition = config
        .process
        .apparmor
        .as_ref()
        .and_then(crate::apparmor::AppArmor::name)
        .map(Transition::reserve)
        .transpose()
        .unwrap_or_else(|reason| fail(reason, 1));
    let executable = match prepare(dir, config, ready) {
        Ok(executable) => executable,
        Err(reason) => fail(reason, 1),
    };
    if let Some(transition) = transition
        && let Err(reason) = transition.verify()
    {
        fail(reason, 1);
    }
    if let Err(reason) = close_others_on_exec() {
        fail(reason, 1);
    }
    if let Err(reason) = lock_down(config) {
        fail(reason, 1);
    }
    let args = &config.process.args;
    let mut command = Command::new(&executable);
    command
        .arg0(&args[0])
        .args(&args[1..])
        .env_clear()
        .current_dir(&config.process.cwd);
    for entry in &config.process.env {
        if let Some((key, value)) = entry.split_once('=') {
            command.env(key, value);
        }
    }
    let e = command.exec();
    fail(format!("exec {executable}: {e}"), 127)
}

/// Marks every descriptor above 2 close-on-exec, so the container gets only
/// its standard input, output and error, whatever its caller leaked: above
/// all never the vault socket to PID 1 (ADR-016, #59 decision 3).
pub(super) fn close_others_on_exec() -> Result<(), String> {
    use nix::libc::{CLOSE_RANGE_CLOEXEC, SYS_close_range, syscall};
    // SAFETY: with CLOSE_RANGE_CLOEXEC, close_range closes nothing; it only
    // sets the close-on-exec flag on descriptors of this process, which has
    // one thread. The arguments are plain integers.
    let result = unsafe { syscall(SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) };
    if result == 0 {
        Ok(())
    } else {
        Err(format!("close_range: {}", std::io::Error::last_os_error()))
    }
}

/// Everything up to the start; returns the executable's path inside the
/// container.
fn prepare(dir: &Path, config: &Config, ready: OwnedFd) -> Result<String, String> {
    let fifo = rustix::fs::open(
        dir.join(FIFO),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open {FIFO}: {e}"))?;

    rustix::mount::mount_change("/", propagation(config.root_propagation()))
        .map_err(|e| format!("set the propagation of /: {e}"))?;

    // The recursive propagation change also affects securityfs. Prune it
    // from recursive host binds, and reject direct binds through aliases.
    let securityfs = "/sys/kernel/security";
    // SECURITYFS_MAGIC from Linux uapi/linux/magic.h.
    match rustix::fs::statfs(securityfs) {
        Ok(fs) if fs.f_type == 0x7363_6673 => {
            rustix::mount::mount_change(securityfs, MountPropagationFlags::UNBINDABLE)
                .map_err(|e| format!("isolate securityfs: {e}"))?;
        }
        Ok(_) | Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(format!("locate securityfs: {error}")),
    }
    let root = Path::new(&config.root.path);
    rustix::mount::mount_bind_recursive(root, root)
        .map_err(|e| format!("bind {}: {e}", root.display()))?;
    let root_fd = rustix::fs::open(
        root,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open {}: {e}", root.display()))?;

    dev(&root_fd)?;
    let mut recursive_mounts = Vec::new();
    for mount in &config.mounts {
        if let Some(tree) =
            mount_one(&root_fd, mount).map_err(|e| format!("mount {}: {e}", mount.destination))?
        {
            recursive_mounts.push((mount.destination.as_str(), tree));
        }
    }
    // After the mounts they hide parts of (/proc, /sys).
    for path in &config.linux.masked_paths {
        mask(&root_fd, path).map_err(|e| format!("mask {path}: {e}"))?;
    }
    for path in &config.linux.readonly_paths {
        read_only(&root_fd, path).map_err(|e| format!("make {path} read-only: {e}"))?;
    }

    recursive_read_only::verify(&root_fd, &recursive_mounts)?;
    drop(recursive_mounts);

    rustix::process::fchdir(&root_fd).map_err(|e| format!("chdir to the root: {e}"))?;
    pivot_to_cwd()?;
    if config.root.readonly {
        rustix::mount::mount_remount("/", MountFlags::BIND | MountFlags::RDONLY, "")
            .map_err(|e| format!("make the root read-only: {e}"))?;
    }
    if let Some(name) = &config.hostname {
        rustix::system::sethostname(name.as_bytes()).map_err(|e| format!("hostname: {e}"))?;
    }

    let name = &config.process.args[0];
    let executable = resolve_executable(name, config.path_var(), is_executable)
        .ok_or_else(|| format!("executable not found: {name}"))?;
    if !Path::new(&config.process.cwd).is_dir() {
        return Err(format!(
            "working directory not found: {}",
            config.process.cwd
        ));
    }

    File::from(ready)
        .write_all(b"r")
        .map_err(|e| format!("report ready: {e}"))?;
    // Never had a writer, so it polls readable only when start writes.
    let mut fds = [PollFd::new(&fifo, PollFlags::IN)];
    loop {
        match poll(&mut fds, None) {
            Ok(_) => break,
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(format!("wait for start: {e}")),
        }
    }
    let mut byte = [0u8; 1];
    match rustix::io::read(&fifo, &mut byte) {
        Ok(1) => Ok(executable),
        _ => Err("never started".to_owned()),
    }
}

/// Changes to the mounted root at cwd and detaches the entire old tree.
pub(super) fn pivot_to_cwd() -> Result<(), String> {
    rustix::process::pivot_root(".", ".").map_err(|e| format!("pivot_root: {e}"))?;
    rustix::mount::unmount(".", UnmountFlags::DETACH)
        .map_err(|e| format!("detach the host root: {e}"))?;
    rustix::process::chdir("/").map_err(|e| format!("chdir /: {e}"))?;
    Ok(())
}

fn is_executable(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `/proc/self/fd/N`: mounts on this land on what `fd` refers to.
fn fd_path(fd: &OwnedFd) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

/// Opens `path` inside the root, as the container would see it.
fn open_in(root: &OwnedFd, path: &str, flags: OFlags) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat2(
        root,
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
    )
}

/// Opens the mount target `path` inside the root, creating it (a directory,
/// or an empty file when `dir` is false) and missing parents.
fn target(root: &OwnedFd, path: &str, dir: bool) -> rustix::io::Result<OwnedFd> {
    let path = path.trim_start_matches('/');
    let mut done = String::new();
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let parent = if done.is_empty() {
            ".".to_owned()
        } else {
            done.clone()
        };
        if !done.is_empty() {
            done.push('/');
        }
        done.push_str(part);
        match open_in(root, &done, OFlags::PATH) {
            Ok(fd) if last => return Ok(fd),
            Ok(_) => continue,
            Err(rustix::io::Errno::NOENT) => {}
            Err(e) => return Err(e),
        }
        let parent = open_in(root, &parent, OFlags::PATH | OFlags::DIRECTORY)?;
        if last && !dir {
            rustix::fs::openat(
                &parent,
                *part,
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o644),
            )?;
        } else {
            rustix::fs::mkdirat(&parent, *part, Mode::from_raw_mode(0o755))?;
        }
    }
    open_in(root, &done, OFlags::PATH)
}

/// A tmpfs on `/dev` with the usual devices and links.
fn dev(root: &OwnedFd) -> Result<(), String> {
    let at = target(root, "/dev", true).map_err(|e| format!("/dev: {e}"))?;
    rustix::mount::mount(
        "tmpfs",
        fd_path(&at),
        "tmpfs",
        MountFlags::NOSUID | MountFlags::STRICTATIME,
        c"mode=755,size=65536k",
    )
    .map_err(|e| format!("mount /dev: {e}"))?;
    // The new tmpfs, not the directory under it.
    let dev = open_in(root, "dev", OFlags::RDONLY | OFlags::DIRECTORY)
        .map_err(|e| format!("open /dev: {e}"))?;
    for name in DEVICES {
        let file = rustix::fs::openat(
            &dev,
            *name,
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o666),
        )
        .map_err(|e| format!("/dev/{name}: {e}"))?;
        rustix::mount::mount_bind(format!("/dev/{name}"), fd_path(&file))
            .map_err(|e| format!("bind /dev/{name}: {e}"))?;
    }
    for (link, to) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        rustix::fs::symlinkat(to, &dev, link).map_err(|e| format!("/dev/{link}: {e}"))?;
    }
    for sub in ["pts", "shm"] {
        rustix::fs::mkdirat(&dev, sub, Mode::from_raw_mode(0o755))
            .map_err(|e| format!("/dev/{sub}: {e}"))?;
    }
    Ok(())
}

fn propagation(p: Propagation) -> MountPropagationFlags {
    MountPropagationFlags::REC
        | match p {
            Propagation::Private => MountPropagationFlags::PRIVATE,
            Propagation::Slave => MountPropagationFlags::DOWNSTREAM,
        }
}

fn flags(o: &MountOptions) -> MountFlags {
    let mut flags = MountFlags::empty();
    for (on, flag) in [
        (o.readonly, MountFlags::RDONLY),
        (o.nosuid, MountFlags::NOSUID),
        (o.nodev, MountFlags::NODEV),
        (o.noexec, MountFlags::NOEXEC),
        (o.noatime, MountFlags::NOATIME),
        (o.strictatime, MountFlags::STRICTATIME),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

/// Opens an existing `path` inside the root; `None` if it is not there.
fn existing(root: &OwnedFd, path: &str) -> rustix::io::Result<Option<OwnedFd>> {
    match open_in(root, path, OFlags::PATH) {
        Ok(fd) => Ok(Some(fd)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Hides `path` as runc does: a directory under an empty read-only tmpfs, a
/// file under `/dev/null`. Missing paths are skipped (#74).
fn mask(root: &OwnedFd, path: &str) -> rustix::io::Result<()> {
    let Some(at) = existing(root, path)? else {
        return Ok(());
    };
    let mode = rustix::fs::fstat(&at)?.st_mode;
    if rustix::fs::FileType::from_raw_mode(mode).is_dir() {
        rustix::mount::mount(
            "tmpfs",
            fd_path(&at),
            "tmpfs",
            MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            c"size=0",
        )
    } else {
        // The host's, as in dev(): pivot_root has not happened yet.
        rustix::mount::mount_bind("/dev/null", fd_path(&at))
    }
}

/// Binds `path` on itself and remounts it read-only (runc's
/// `readonlyPath`). Missing paths are skipped.
fn read_only(root: &OwnedFd, path: &str) -> rustix::io::Result<()> {
    let Some(at) = existing(root, path)? else {
        return Ok(());
    };
    rustix::mount::mount_bind_recursive(fd_path(&at), fd_path(&at))?;
    // The fd still names what is under the new mount.
    let Some(mounted) = existing(root, path)? else {
        return Err(rustix::io::Errno::NOENT);
    };
    rustix::mount::mount_remount(
        fd_path(&mounted),
        MountFlags::BIND
            | MountFlags::RDONLY
            | MountFlags::NOSUID
            | MountFlags::NODEV
            | MountFlags::NOEXEC,
        "",
    )
}

fn mount_one(root: &OwnedFd, mount: &Mount) -> Result<Option<OwnedFd>, String> {
    let o = mount.options().map_err(|e| e.to_string())?;
    if o.recursive_read_only {
        let source = mount.source.as_deref().ok_or("bind source missing")?;
        return recursive_read_only::bind(root, source, &mount.destination).map(Some);
    }
    let flags = flags(&o);
    if o.bind {
        let source = mount.source.as_deref().unwrap_or_default();
        let dir = std::fs::metadata(source)
            .map_err(|e| format!("source {source}: {e}"))?
            .is_dir();
        let at = target(root, &mount.destination, dir).map_err(|e| e.to_string())?;
        if o.recursive {
            rustix::mount::mount_bind_recursive(source, fd_path(&at))
        } else {
            rustix::mount::mount_bind(source, fd_path(&at))
        }
        .map_err(|e| format!("bind {source}: {e}"))?;
        if !flags.is_empty() || o.propagation.is_some() {
            // The fd still names the directory under the new mount.
            let mounted =
                open_in(root, &mount.destination, OFlags::PATH).map_err(|e| e.to_string())?;
            if !flags.is_empty() {
                rustix::mount::mount_remount(fd_path(&mounted), MountFlags::BIND | flags, "")
                    .map_err(|e| format!("remount: {e}"))?;
            }
            if let Some(p) = o.propagation {
                rustix::mount::mount_change(fd_path(&mounted), propagation(p))
                    .map_err(|e| format!("propagation: {e}"))?;
            }
        }
    } else {
        let typ = mount.typ.as_deref().unwrap_or_default();
        let source = mount.source.as_deref().unwrap_or(typ);
        let at = target(root, &mount.destination, true).map_err(|e| e.to_string())?;
        let data = CString::new(o.data.clone()).map_err(|e| e.to_string())?;
        let data = (!o.data.is_empty()).then_some(data.as_c_str());
        rustix::mount::mount(source, fd_path(&at), typ, flags, data).map_err(|e| e.to_string())?;
    }
    Ok(None)
}

/// The last steps before exec, in the order of ADR-004 and runc (#74):
/// bounding set, user, capability sets, ambient set, no_new_privs, seccomp.
pub(super) fn lock_down(config: &Config) -> Result<(), String> {
    use rustix::thread::{CapabilitySet, CapabilitySets};
    // Built first: allocation and errors before anything is dropped.
    let filters = match &config.linux.seccomp {
        Some(profile) => {
            let arch = seccomp::Arch::NATIVE.ok_or("seccomp: unsupported architecture")?;
            seccomp::compile(profile, arch).map_err(|e| format!("seccomp: {e}"))?
        }
        None => Vec::new(),
    };
    let none = Capabilities::default();
    let caps = config.process.capabilities.as_ref().unwrap_or(&none);
    let set = |names: &[String]| {
        capability::bits(names)
            .map(CapabilitySet::from_bits_retain)
            .map_err(|name| format!("unknown capability {name}"))
    };
    drop_bounding_except(set(&caps.bounding)?)?;
    // Keep the permitted set across setuid, then cut it to what is asked.
    rustix::thread::set_keep_capabilities(true).map_err(|e| format!("keepcaps: {e}"))?;
    switch_user(config)?;
    rustix::thread::set_keep_capabilities(false).map_err(|e| format!("keepcaps: {e}"))?;
    let sets = CapabilitySets {
        effective: set(&caps.effective)?,
        permitted: set(&caps.permitted)?,
        inheritable: set(&caps.inheritable)?,
    };
    rustix::thread::set_capabilities(None, sets).map_err(|e| format!("capset: {e}"))?;
    for name in &caps.ambient {
        let cap = set(std::slice::from_ref(name))?;
        rustix::thread::configure_capability_in_ambient_set(cap, true)
            .map_err(|e| format!("ambient {name} (needs permitted and inheritable): {e}"))?;
    }
    if config.process.no_new_privileges {
        rustix::thread::set_no_new_privs(true).map_err(|e| format!("no_new_privs: {e}"))?;
    }
    // Last: from here on only the calls the profile allows, up to exec.
    seccomp::install(&filters)?;
    Ok(())
}

pub(super) fn drop_bounding_except(bounding: rustix::thread::CapabilitySet) -> Result<(), String> {
    use rustix::thread::CapabilitySet;
    // Needs CAP_SETPCAP, so before anything else is dropped. Numbers past
    // the kernel's last capability fail with EINVAL; there is nothing to drop.
    for number in 0..64 {
        let cap = CapabilitySet::from_bits_retain(1u64 << number);
        if bounding.contains(cap) {
            continue;
        }
        match rustix::thread::remove_capability_from_bounding_set(cap) {
            Ok(()) | Err(rustix::io::Errno::INVAL) => {}
            Err(e) => {
                return Err(format!(
                    "drop capability {number} from the bounding set: {e}"
                ));
            }
        }
    }
    Ok(())
}

/// Groups, group and user, in that order: after setuid the others are not
/// allowed. All IDs are set (real, effective, saved).
fn switch_user(config: &Config) -> Result<(), String> {
    use rustix::process::{Gid, Uid};
    let user = &config.process.user;
    let groups: Vec<Gid> = user
        .additional_gids
        .iter()
        .map(|g| Gid::from_raw(*g))
        .collect();
    rustix::thread::set_thread_groups(&groups).map_err(|e| format!("setgroups: {e}"))?;
    let gid = Gid::from_raw(user.gid);
    rustix::thread::set_thread_res_gid(gid, gid, gid).map_err(|e| format!("setgid: {e}"))?;
    let uid = Uid::from_raw(user.uid);
    rustix::thread::set_thread_res_uid(uid, uid, uid).map_err(|e| format!("setuid: {e}"))?;
    Ok(())
}
