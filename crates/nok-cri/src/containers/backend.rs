//! What runs CRI containers: nokd's node, which also runs the debug
//! containers, so that one watch thread, one overlay root and one log copy
//! serve both. Blocking calls.

use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use nok_runtime::config::{Config, Resources};
use nok_runtime::{Exit, Status};

use super::convert::Prepared;
use crate::metrics::ContainerLabels;
use crate::v1::Metric;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    #[error("container {0} not found")]
    NotFound(String),
    #[error("image {0} is not pulled")]
    NoImage(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotSupported(String),
    #[error("{0}")]
    Precondition(String),
    #[error("{0}")]
    Failed(String),
}

/// A container as the runtime sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub status: Status,
    /// Unix times in seconds.
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    pub exit: Option<Exit>,
    pub oom_killed: bool,
    pub pid: u32,
}

/// Keep the selected helper paired with the runner that speaks its protocol.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub enum ExecSyncCommand {
    Legacy(Command),
    Managed(Command),
}

pub trait Backend: Send + Sync + 'static {
    /// Whether this backend can apply a private recursive read-only bind.
    fn supports_recursive_read_only(&self) -> bool {
        false
    }

    /// Unpacks `image` (a name or ID, as kubelet gives it) and mounts the
    /// root filesystem of container `id`. Also reads the image's
    /// `/etc/passwd` and `/etc/group`, without leaving the root.
    fn prepare(&self, id: &str, image: &str) -> Result<Prepared, BackendError>;
    /// Resolves a CRI request against the node's approved policy.
    fn apparmor(
        &self,
        profile: super::apparmor::Profile,
    ) -> Result<Option<nok_runtime::apparmor::AppArmor>, BackendError> {
        use super::apparmor::Profile;
        use nok_runtime::apparmor::AppArmor;
        match profile {
            Profile::Unspecified => Ok(None),
            Profile::Unconfined => Ok(Some(AppArmor::Unconfined)),
            _ => Err(BackendError::Precondition(
                "AppArmor policy is not configured".to_owned(),
            )),
        }
    }

    /// Creates the container, not started; its output goes to the CRI log
    /// at `log`, or nowhere. With `stdin`, its standard input is a pipe
    /// that [`Backend::stdin`] writes (WBS 3.11).
    fn create(
        &self,
        id: &str,
        config: &Config,
        log: Option<&Path>,
        stdin: bool,
    ) -> Result<(), BackendError>;
    fn start(&self, id: &str) -> Result<(), BackendError>;

    /// Connects the existing pidfd watcher to the enabled NRI lifecycle.
    fn watch_exits(&self, _store: std::sync::Weak<super::Containers>) {}

    /// Sends `signal`; a container that has ended is not an error.
    fn signal(&self, id: &str, signal: i32) -> Result<(), BackendError>;
    /// `None` when the runtime does not know `id`.
    fn state(&self, id: &str) -> Option<State>;
    /// Updates a created or running container's resource limits.
    fn update(&self, id: &str, resources: &Resources) -> Result<(), BackendError>;
    /// Reopens the running container's actual log writer synchronously.
    fn reopen_log(&self, id: &str) -> Result<(), BackendError>;
    /// Reads the container cgroup statistics.
    fn stats(&self, id: &str) -> Result<nok_runtime::cgroup::Stats, BackendError>;
    /// Samples a verified running generation outside the runtime table lock.
    /// None means the target was not running or its sampled generation ended.
    /// Errors from a live generation must be returned, including provider failures.
    fn metrics(
        &self,
        _labels: ContainerLabels<'_>,
        _deadline: Instant,
    ) -> Result<Option<Vec<Metric>>, tonic::Status> {
        Err(tonic::Status::unimplemented("container metrics backend"))
    }

    /// Kills and deletes the container and its root filesystem. A missing
    /// one is fine.
    fn remove(&self, id: &str) -> Result<(), BackendError>;

    /// The helper that runs `cmd` in running container `id` (`Exec`,
    /// `ExecSync`; WBS 3.11), to be given standard input, output and error
    /// (with `tty`, a pty's slave) and spawned. Its exit code is the
    /// command's. Without a tty it is spawned as the leader of a new process
    /// group, with a tty it starts a session; SIGKILL to that group ends the
    /// command too.
    fn exec(&self, id: &str, cmd: &[String], tty: bool) -> Result<Command, BackendError> {
        let _ = (cmd, tty);
        Err(BackendError::NotFound(id.to_owned()))
    }

    /// Selects a helper for an opted-in test VM. Backends without the private
    /// control protocol continue using the ordinary non-TTY helper.
    #[cfg(target_os = "linux")]
    fn exec_sync(&self, id: &str, cmd: &[String]) -> Result<ExecSyncCommand, BackendError> {
        self.exec(id, cmd, false).map(ExecSyncCommand::Legacy)
    }

    /// A writer of container `id`'s standard input (`Attach`); `None` if it
    /// has none or it was closed.
    fn stdin(&self, id: &str) -> Option<OwnedFd> {
        let _ = id;
        None
    }

    /// Closes container `id`'s standard input for good (`stdin_once`).
    fn close_stdin(&self, id: &str) {
        let _ = id;
    }
}

/// For hosts that cannot run containers (tests outside Linux, crictl tests
/// without root): creating fails, and nothing is ever found.
#[derive(Debug, Default)]
pub struct NoContainers;

impl Backend for NoContainers {
    fn prepare(&self, _id: &str, _image: &str) -> Result<Prepared, BackendError> {
        Err(BackendError::Failed(
            "this host cannot run containers".to_owned(),
        ))
    }

    fn create(
        &self,
        id: &str,
        _config: &Config,
        _log: Option<&Path>,
        _stdin: bool,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotFound(id.to_owned()))
    }

    fn start(&self, id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotFound(id.to_owned()))
    }

    fn signal(&self, _id: &str, _signal: i32) -> Result<(), BackendError> {
        Ok(())
    }

    fn state(&self, _id: &str) -> Option<State> {
        None
    }

    fn update(&self, id: &str, _resources: &Resources) -> Result<(), BackendError> {
        Err(BackendError::NotFound(id.to_owned()))
    }

    fn reopen_log(&self, id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotFound(id.to_owned()))
    }

    fn stats(&self, id: &str) -> Result<nok_runtime::cgroup::Stats, BackendError> {
        Err(BackendError::NotFound(id.to_owned()))
    }

    fn remove(&self, _id: &str) -> Result<(), BackendError> {
        Ok(())
    }
}
