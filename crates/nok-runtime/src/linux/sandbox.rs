//! Creating and removing pod sandboxes (ADR-006, #94 decision 3).
//!
//! The caller writes the [`SandboxSpec`] to the sandbox directory and runs the
//! helper in sandbox mode (`nokd runtime-init sandbox <dir>`). The helper, a
//! fresh single-threaded process in the host's mount namespace, unshares the
//! namespaces, sets the host name, `lo` and the sysctls, bind-mounts
//! `/proc/self/ns/<kind>` onto `<dir>/ns/<kind>` and exits. The bind mounts
//! keep the namespaces alive with no process in them.

mod network_namespace;

use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nix::sched::CloneFlags;
use rustix::mount::{MountPropagationFlags, UnmountFlags};
use rustix::thread::LinkNameSpaceType;

use super::{ERROR, Error, Helper, io_error, loopback};
use crate::config::check_id;
use crate::sandbox::{NS_DIR, NsKind, SandboxSpec};

/// Where nokd keeps sandbox directories (a private mount).
pub const SANDBOX_DIR: &str = "/run/nok/sandboxes";
const SPEC: &str = "spec.json";
/// How long [`Sandboxes::connect`] waits for the Pod's port.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Creates and removes sandboxes under one directory.
#[derive(Debug, Clone)]
pub struct Sandboxes {
    root: PathBuf,
    helper: Helper,
}

impl Sandboxes {
    pub fn new(root: impl Into<PathBuf>, helper: Helper) -> Self {
        Self {
            root: root.into(),
            helper,
        }
    }

    /// nokd's sandboxes: [`SANDBOX_DIR`] and [`Helper::nokd`].
    pub fn system() -> Self {
        Self::new(SANDBOX_DIR, Helper::nokd())
    }

    /// Makes the root directory a private mount, binding it onto itself the
    /// first time, so that the namespace bind mounts under it never propagate
    /// into other mount namespaces. Safe to call again after a restart.
    pub fn prepare(&self) -> Result<(), Error> {
        let root = &self.root;
        fs::create_dir_all(root).map_err(io_error(format!("create {}", root.display())))?;
        let private = || rustix::mount::mount_change(root, MountPropagationFlags::PRIVATE);
        match private() {
            Ok(()) => return Ok(()),
            // Not a mount point yet.
            Err(rustix::io::Errno::INVAL) => {}
            Err(e) => {
                return Err(io_error(format!("make {} private", root.display()))(
                    e.into(),
                ));
            }
        }
        rustix::mount::mount_bind(root, root)
            .map_err(|e| io_error(format!("bind {}", root.display()))(e.into()))?;
        private().map_err(|e| io_error(format!("make {} private", root.display()))(e.into()))
    }

    /// The pinned namespace file of `kind` in sandbox `id`.
    pub fn ns_path(&self, id: &str, kind: NsKind) -> PathBuf {
        self.root.join(id).join(NS_DIR).join(kind.name())
    }

    /// Creates sandbox `id`. On failure nothing of it is left.
    pub fn create(&self, id: &str, spec: &SandboxSpec) -> Result<(), Error> {
        check_id(id)?;
        spec.validate()
            .map_err(|e| Error::Setup(format!("sandbox {id}: {e}")))?;
        let dir = self.root.join(id);
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Error::Exists(id.to_owned()));
            }
            Err(e) => return Err(io_error(format!("create {}", dir.display()))(e)),
        }
        match self.run_helper(&dir, spec) {
            Ok(()) => Ok(()),
            Err(error) => Err(match self.remove(id) {
                Ok(()) => error,
                Err(e) => Error::Setup(format!("{error}; cleaning up failed too: {e}")),
            }),
        }
    }

    fn run_helper(&self, dir: &Path, spec: &SandboxSpec) -> Result<(), Error> {
        let json = serde_json::to_vec(spec).map_err(|e| Error::Setup(e.to_string()))?;
        fs::write(dir.join(SPEC), json).map_err(io_error(format!("write {SPEC}")))?;
        let status = Command::new(&self.helper.program)
            .args(&self.helper.args)
            .arg("sandbox")
            .arg(dir)
            .env_clear()
            .status()
            .map_err(io_error("run the sandbox helper"))?;
        if status.success() {
            return Ok(());
        }
        let reason = fs::read_to_string(dir.join(ERROR)).unwrap_or_default();
        Err(Error::Setup(match reason.trim() {
            "" => format!("sandbox helper ended with {status}"),
            text => text.to_owned(),
        }))
    }

    /// Connects to `port` on 127.0.0.1 in the network namespace of sandbox
    /// `id` (CRI `PortForward`, WBS 3.11); on the host's if the sandbox has
    /// none pinned (host network). A thread of its own joins the namespace,
    /// connects and ends: `setns` changes only the calling thread, and the
    /// socket stays in the namespace it was made in.
    pub fn connect(&self, id: &str, port: u16) -> Result<TcpStream, Error> {
        check_id(id)?;
        let path = self.ns_path(id, NsKind::Net);
        let netns = match fs::File::open(&path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(format!("open {}", path.display()))(e)),
        };
        let connecting = std::thread::Builder::new()
            .name("portforward".to_owned())
            .spawn(move || {
                if let Some(netns) = netns {
                    rustix::thread::move_into_link_name_space(
                        netns.as_fd(),
                        Some(LinkNameSpaceType::Network),
                    )
                    .map_err(|e| io_error("join the Pod's network")(e.into()))?;
                }
                let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
                    .map_err(io_error(format!("connect to port {port}")))
            })
            .map_err(io_error("start a thread"))?;
        connecting
            .join()
            .map_err(|_| Error::Setup("the connecting thread panicked".to_owned()))?
    }

    /// Unpins the namespaces of sandbox `id` and removes its directory. A
    /// missing sandbox is not an error.
    pub fn remove(&self, id: &str) -> Result<(), Error> {
        check_id(id)?;
        let dir = self.root.join(id);
        let Some(_lock) = super::pod_init::lock_sandbox(&dir).map_err(io_error("lock sandbox"))?
        else {
            return Ok(());
        };
        if super::pod_init::has_state(&dir).map_err(io_error("check pod-init state"))? {
            return Err(Error::Setup(format!("sandbox {id}: remove pod-init first")));
        }
        for kind in NsKind::ALL {
            let path = self.ns_path(id, kind);
            match rustix::mount::unmount(&path, UnmountFlags::DETACH) {
                // Not mounted, or not there.
                Ok(()) | Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOENT) => {}
                Err(e) => return Err(io_error(format!("unmount {}", path.display()))(e.into())),
            }
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error(format!("remove {}", dir.display()))(e)),
        }
    }
}

/// The helper's sandbox mode: returns 0 once the namespaces are pinned, 1
/// after writing the reason to the `error` file.
pub fn helper_main(dir: &str) -> i32 {
    let dir = Path::new(dir);
    match run(dir) {
        Ok(()) => 0,
        Err(reason) => {
            let _ = fs::write(dir.join(ERROR), reason);
            1
        }
    }
}

fn run(dir: &Path) -> Result<(), String> {
    let json = fs::read(dir.join(SPEC)).map_err(|e| format!("read {SPEC}: {e}"))?;
    let spec: SandboxSpec =
        serde_json::from_slice(&json).map_err(|e| format!("parse {SPEC}: {e}"))?;
    spec.validate().map_err(|e| e.to_string())?;

    let mut flags = CloneFlags::empty();
    for kind in spec.namespaces() {
        flags |= match kind {
            NsKind::Net => CloneFlags::CLONE_NEWNET,
            NsKind::Ipc => CloneFlags::CLONE_NEWIPC,
            NsKind::Uts => CloneFlags::CLONE_NEWUTS,
        };
    }
    // Never CLONE_FILES, the one flag that makes unshare unsound in a
    // threaded process; this process has one thread anyway.
    nix::sched::unshare(flags).map_err(|e| format!("unshare: {e}"))?;
    if let Some(name) = &spec.hostname {
        rustix::system::sethostname(name.as_bytes()).map_err(|e| format!("hostname: {e}"))?;
    }
    if spec.network {
        loopback::up()?;
    }
    // validate() allowed only plain paths of namespaced sysctls.
    for (path, value) in &spec.sysctls {
        fs::write(Path::new("/proc/sys").join(path), value)
            .map_err(|e| format!("sysctl {path}: {e}"))?;
    }

    let ns = dir.join(NS_DIR);
    // Namespace pins and future per-sandbox runtime state are host-private.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&ns)
        .map_err(|e| format!("create {NS_DIR}: {e}"))?;
    for kind in spec.namespaces() {
        let target = ns.join(kind.name());
        fs::File::create(&target).map_err(|e| format!("create {}: {e}", target.display()))?;
        rustix::mount::mount_bind(format!("/proc/self/ns/{}", kind.name()), &target)
            .map_err(|e| format!("pin the {} namespace: {e}", kind.name()))?;
    }
    Ok(())
}
