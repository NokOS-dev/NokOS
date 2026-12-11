//! Creating, starting, stopping and deleting containers (ADR-004).
//!
//! The caller (nokd) is multi-threaded, so it never forks into Rust code. It
//! writes the configuration to the container's directory and runs the helper
//! (`nokd runtime-init <dir> <cgroup>`) with `std::process::Command`. The
//! helper, a fresh single-threaded process, joins the cgroup, unshares the
//! namespaces and forks the container's init ([`init`]). The init prepares the
//! mounts and waits on `exec.fifo`; the helper exits once it is ready, so the
//! init becomes a child of the caller, which must be a child subreaper
//! (ADR-007).
//!
//! Until WBS 2.10 the container keeps root's capabilities and has no seccomp
//! filter; until WBS 2.9 its cgroup has no limits.

mod helper;
mod init;

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::process::Pid;

use crate::config::ConfigError;

/// Where nokd keeps container directories.
pub const STATE_DIR: &str = "/run/nok/containers";
/// The cgroup v2 hierarchy.
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";

const CONFIG: &str = "config.json";
const FIFO: &str = "exec.fifo";
const ERROR: &str = "error";
const PID: &str = "pid";

/// How long [`Runtime::delete`] waits for a cgroup to empty after killing it.
const CGROUP_EMPTY_WAIT: Duration = Duration::from_secs(2);

/// The program that runs as the helper, before the container directory and
/// cgroup arguments.
#[derive(Debug, Clone)]
pub struct Helper {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl Helper {
    /// nokd itself, with its hidden `runtime-init` command.
    pub fn nokd() -> Self {
        Self {
            program: PathBuf::from("/proc/self/exe"),
            args: vec!["runtime-init".to_owned()],
        }
    }
}

/// Standard input, output and error of the container; `None` is /dev/null.
#[derive(Debug, Default)]
pub struct Stdio {
    pub stdin: Option<OwnedFd>,
    pub stdout: Option<OwnedFd>,
    pub stderr: Option<OwnedFd>,
}

/// How a container's process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Ready, waiting for [`Runtime::start`].
    Created,
    Running,
    Stopped,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("container {0} already exists")]
    Exists(String),
    #[error("the calling process must be a child subreaper (ADR-007)")]
    NotSubreaper,
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("container setup failed: {0}")]
    Setup(String),
    #[error("container {0} is still running")]
    Running(String),
    #[error("container {0} was already started")]
    Started(String),
    #[error("container {0} has ended")]
    Ended(String),
}

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
    let context = context.into();
    move |source| Error::Io { context, source }
}

fn errno(context: impl Into<String>) -> impl FnOnce(rustix::io::Errno) -> Error {
    let context = context.into();
    move |e| Error::Io {
        context,
        source: e.into(),
    }
}

/// A created container. Dropping it does not stop or delete it.
#[derive(Debug)]
pub struct Container {
    id: String,
    dir: PathBuf,
    cgroup: PathBuf,
    pid: Pid,
    pidfd: OwnedFd,
    started: bool,
    exit: Option<Exit>,
}

impl Container {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The container's first process, as seen from the host.
    pub fn pid(&self) -> Pid {
        self.pid
    }

    pub fn pidfd(&self) -> BorrowedFd<'_> {
        self.pidfd.as_fd()
    }

    pub fn cgroup(&self) -> &Path {
        &self.cgroup
    }

    /// Set once [`Runtime::wait`] or [`Runtime::stop`] has collected it.
    pub fn exit(&self) -> Option<Exit> {
        self.exit
    }
}
