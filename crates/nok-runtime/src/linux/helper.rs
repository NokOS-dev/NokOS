//! The helper: `nokd runtime-init <dir> <cgroup>`, a single-threaded process.

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{Mode, OFlags};
use rustix::thread::UnshareFlags;

use super::{CONFIG, ERROR, PID, init};
use crate::config::{Config, NamespaceType};

/// Runs the helper and returns its exit code: 0 once the container's init is
/// ready, 1 after writing the reason to the `error` file.
///
/// Must be called first thing in a fresh process, before any thread starts:
/// it forks and the child runs Rust code.
pub fn helper_main(args: &[String]) -> i32 {
    if let [mode, rest @ ..] = args
        && matches!(
            mode.as_str(),
            "pod-init" | "pod-init-launch" | "pod-init-child"
        )
    {
        return super::pod_init::helper_main(mode, rest);
    }
    if let [mode, dir] = args
        && mode == "sandbox"
    {
        return super::sandbox::helper_main(dir);
    }
    if let [mode, rest @ ..] = args
        && mode == "exec"
    {
        return super::exec::helper_main(rest);
    }
    let [dir, cgroup] = args else {
        eprintln!("usage: runtime-init <container dir> <cgroup dir> | sandbox <sandbox dir>");
        return 2;
    };
    // The helper and the container's init share the new mount namespace, so
    // the init's pivot_root moves the helper's root too and host paths stop
    // resolving. Everything written after the fork goes through this
    // descriptor.
    let dir_fd = match rustix::fs::open(
        dir.as_str(),
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("runtime-init: open {dir}: {e}");
            return 1;
        }
    };
    match run(Path::new(dir), &dir_fd, Path::new(cgroup)) {
        Ok(code) => code,
        Err(reason) => {
            let _ = write_in(&dir_fd, ERROR, reason.as_bytes());
            1
        }
    }
}

fn run(dir: &Path, dir_fd: &OwnedFd, cgroup: &Path) -> Result<i32, String> {
    let json = fs::read(dir.join(CONFIG)).map_err(|e| format!("read {CONFIG}: {e}"))?;
    let config: Config =
        serde_json::from_slice(&json).map_err(|e| format!("parse {CONFIG}: {e}"))?;
    config.validate().map_err(|e| e.to_string())?;

    // Children inherit the cgroup, so the container starts in it.
    fs::write(cgroup.join("cgroup.procs"), "0")
        .map_err(|e| format!("join cgroup {}: {e}", cgroup.display()))?;
    // Joined first, from the host's mount namespace where the paths are.
    for ns in &config.linux.namespaces {
        if let Some(path) = &ns.path {
            join(ns.typ, path)?;
        }
    }
    let mut flags = UnshareFlags::empty();
    for ns in config
        .linux
        .namespaces
        .iter()
        .filter(|ns| ns.path.is_none())
    {
        flags |= match ns.typ {
            NamespaceType::Pid => UnshareFlags::NEWPID,
            NamespaceType::Network => UnshareFlags::NEWNET,
            NamespaceType::Mount => UnshareFlags::NEWNS,
            NamespaceType::Ipc => UnshareFlags::NEWIPC,
            NamespaceType::Uts => UnshareFlags::NEWUTS,
            NamespaceType::Cgroup => UnshareFlags::NEWCGROUP,
        };
    }
    // SAFETY: FILES is never among the flags, and this process has one thread,
    // so no other thread can see a changed file table.
    unsafe { rustix::thread::unshare_unsafe(flags) }.map_err(|e| format!("unshare: {e}"))?;

    let (ready_read, ready_write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
        .map_err(|e| format!("pipe: {e}"))?;
    // SAFETY: this process has one thread (see `helper_main`), so the child
    // may allocate and run any code. It is the first process of the new PID
    // namespace.
    match unsafe { nix::unistd::fork() }.map_err(|e| format!("fork: {e}"))? {
        nix::unistd::ForkResult::Child => {
            drop(ready_read);
            init::run(dir, &config, ready_write)
        }
        nix::unistd::ForkResult::Parent { child } => {
            drop(ready_write);
            let mut byte = [0u8; 1];
            let ready =
                matches!(fs::File::from(ready_read).read(&mut byte), Ok(1)) && byte == *b"r";
            if ready {
                write_in(dir_fd, PID, child.as_raw().to_string().as_bytes())
                    .map_err(|e| format!("write {PID}: {e}"))?;
                Ok(0)
            } else {
                let status = nix::sys::wait::waitpid(child, None);
                // The init writes the reason itself; if it could not, say how
                // it ended.
                let written = read_in(dir_fd, ERROR).is_ok_and(|text| !text.trim().is_empty());
                if !written {
                    let _ = write_in(
                        dir_fd,
                        ERROR,
                        format!("container init ended without a reason: {status:?}").as_bytes(),
                    );
                }
                Ok(1)
            }
        }
    }
}

/// Joins the namespace pinned at `path` (a Pod sandbox's). `setns` checks
/// that the file is a namespace of this type.
fn join(typ: NamespaceType, path: &str) -> Result<(), String> {
    use nix::sched::CloneFlags;
    let flag = match typ {
        NamespaceType::Network => CloneFlags::CLONE_NEWNET,
        NamespaceType::Ipc => CloneFlags::CLONE_NEWIPC,
        NamespaceType::Uts => CloneFlags::CLONE_NEWUTS,
        other => return Err(format!("namespace {other:?} cannot be joined")),
    };
    let fd = rustix::fs::open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
        .map_err(|e| format!("open namespace {path}: {e}"))?;
    nix::sched::setns(&fd, flag).map_err(|e| format!("join namespace {path}: {e}"))
}

fn read_in(dir: &OwnedFd, name: &str) -> io::Result<String> {
    let fd = rustix::fs::openat(dir, name, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
    let mut text = String::new();
    fs::File::from(fd).read_to_string(&mut text)?;
    Ok(text)
}

/// Replaces `name` in `dir` with `data` (temporary file, then rename).
fn write_in(dir: &OwnedFd, name: &str, data: &[u8]) -> io::Result<()> {
    let temporary = format!(".{name}.tmp");
    let fd = rustix::fs::openat(
        dir,
        temporary.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )?;
    fs::File::from(fd).write_all(data)?;
    rustix::fs::renameat(dir, temporary.as_str(), dir, name)?;
    Ok(())
}
