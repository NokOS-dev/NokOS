//! What runs CRI containers: nokd's node, which also runs the debug
//! containers, so that one watch thread, one overlay root and one log copy
//! serve both. Blocking calls.

use std::path::Path;

use nok_runtime::config::Config;
use nok_runtime::{Exit, Status};

use super::convert::Prepared;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    #[error("container {0} not found")]
    NotFound(String),
    #[error("image {0} is not pulled")]
    NoImage(String),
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

pub trait Backend: Send + Sync + 'static {
    /// Unpacks `image` (a name or ID, as kubelet gives it) and mounts the
    /// root filesystem of container `id`. Also reads the image's
    /// `/etc/passwd` and `/etc/group`, without leaving the root.
    fn prepare(&self, id: &str, image: &str) -> Result<Prepared, BackendError>;
    /// Creates the container, not started; its output goes to the CRI log
    /// at `log`, or nowhere.
    fn create(&self, id: &str, config: &Config, log: Option<&Path>) -> Result<(), BackendError>;
    fn start(&self, id: &str) -> Result<(), BackendError>;
    /// Sends `signal`; a container that has ended is not an error.
    fn signal(&self, id: &str, signal: i32) -> Result<(), BackendError>;
    /// `None` when the runtime does not know `id`.
    fn state(&self, id: &str) -> Option<State>;
    /// Kills and deletes the container and its root filesystem. A missing
    /// one is fine.
    fn remove(&self, id: &str) -> Result<(), BackendError>;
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

    fn create(&self, id: &str, _config: &Config, _log: Option<&Path>) -> Result<(), BackendError> {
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

    fn remove(&self, _id: &str) -> Result<(), BackendError> {
        Ok(())
    }
}
