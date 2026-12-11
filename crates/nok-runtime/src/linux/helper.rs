//! The helper: `nokd runtime-init <dir> <cgroup>`, a single-threaded process.

use std::fs;
use std::io::Read;
use std::path::Path;

use rustix::thread::UnshareFlags;

use super::{CONFIG, ERROR, PID, init};
use crate::config::{Config, NamespaceType};

/// Runs the helper and returns its exit code: 0 once the container's init is
/// ready, 1 after writing the reason to the `error` file.
///
/// Must be called first thing in a fresh process, before any thread starts:
/// it forks and the child runs Rust code.
pub fn helper_main(args: &[String]) -> i32 {
    let [dir, cgroup] = args else {
        eprintln!("usage: runtime-init <container dir> <cgroup dir>");
        return 2;
    };
    let dir = Path::new(dir);
    match run(dir, Path::new(cgroup)) {
        Ok(code) => code,
        Err(reason) => {
            let _ = fs::write(dir.join(ERROR), &reason);
            1
        }
    }
}

fn run(dir: &Path, cgroup: &Path) -> Result<i32, String> {
    let json = fs::read(dir.join(CONFIG)).map_err(|e| format!("read {CONFIG}: {e}"))?;
    let config: Config =
        serde_json::from_slice(&json).map_err(|e| format!("parse {CONFIG}: {e}"))?;
    config.validate().map_err(|e| e.to_string())?;

    // Children inherit the cgroup, so the container starts in it.
    fs::write(cgroup.join("cgroup.procs"), "0")
        .map_err(|e| format!("join cgroup {}: {e}", cgroup.display()))?;
    let mut flags = UnshareFlags::empty();
    for ns in &config.linux.namespaces {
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
                nok_common::fs::write_atomic(&dir.join(PID), child.as_raw().to_string().as_bytes())
                    .map_err(|e| e.to_string())?;
                Ok(0)
            } else {
                // The init wrote the reason to the error file.
                let _ = nix::sys::wait::waitpid(child, None);
                Ok(1)
            }
        }
    }
}
