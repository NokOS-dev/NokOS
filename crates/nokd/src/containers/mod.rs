//! Debug containers of the management API (WBS 2.13, ADR-011).
//!
//! [`request`] checks what a client asks for, [`spec`] turns a checked request
//! and the image's config into the container configuration, [`registry`]
//! takes the registry settings from the machine configuration. The service
//! (`crate::service`) talks to a [`Containers`]: on Linux the node itself
//! (`node`), elsewhere [`Unsupported`], and a fake in tests.

#[cfg(target_os = "linux")]
pub mod cri;
#[cfg(target_os = "linux")]
mod logs;
#[cfg(target_os = "linux")]
pub mod node;
mod proto;
pub mod record;
pub mod registry;
pub mod request;
pub mod spec;
#[cfg(target_os = "linux")]
pub mod watch;

use std::path::PathBuf;
use std::time::Duration;

use nok_image::reference::Reference;
use nok_runtime::{Exit, Status as RunStatus};

pub use request::{Network, RunSpec};

/// What callers may see of a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub id: String,
    /// Empty for a container not made through the management API.
    pub image: String,
    pub status: RunStatus,
    pub pid: u32,
    /// Unix times in seconds.
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    pub exit: Option<Exit>,
    pub oom_killed: bool,
    pub command: Vec<String>,
    pub network: Network,
}

/// A pulled image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pulled {
    pub image: String,
    pub digest: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ContainerError {
    #[error("{0}")]
    Invalid(String),
    #[error("no container {0}")]
    NotFound(String),
    #[error("container {0} already exists")]
    Exists(String),
    #[error("image {0} is not on this node; pull it first")]
    NoImage(String),
    #[error("container {0} is still running; stop it first")]
    Running(String),
    #[error("container {0} is not running")]
    NotRunning(String),
    #[error("{0}")]
    Exhausted(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Failed(String),
}

impl From<ContainerError> for tonic::Status {
    fn from(e: ContainerError) -> Self {
        use tonic::Code;
        let code = match &e {
            ContainerError::Invalid(_) => Code::InvalidArgument,
            ContainerError::NotFound(_) => Code::NotFound,
            ContainerError::Exists(_) => Code::AlreadyExists,
            ContainerError::NoImage(_)
            | ContainerError::Running(_)
            | ContainerError::NotRunning(_) => Code::FailedPrecondition,
            ContainerError::Exhausted(_) => Code::ResourceExhausted,
            ContainerError::Unavailable(_) => Code::Unavailable,
            ContainerError::Failed(_) => Code::Internal,
        };
        tonic::Status::new(code, e.to_string())
    }
}

/// The containers of the node. Methods may take long; callers should not hold
/// locks across them.
#[tonic::async_trait]
pub trait Containers: Send + Sync + std::fmt::Debug + 'static {
    /// Downloads the image and unpacks its layers.
    async fn pull(&self, image: Reference) -> Result<Pulled, ContainerError>;
    /// Creates and starts a container; returns its pid.
    async fn run(&self, spec: RunSpec) -> Result<u32, ContainerError>;
    /// Every container, by ID.
    async fn list(&self) -> Vec<Info>;
    /// SIGTERM now, SIGKILL after `timeout` if it still runs.
    async fn stop(&self, id: &str, timeout: Duration) -> Result<(), ContainerError>;
    /// Removes a stopped container and its root filesystem.
    async fn remove(&self, id: &str) -> Result<(), ContainerError>;
    /// The container's CRI log (WBS 2.12), and whether its process may still
    /// write to it.
    async fn log(&self, id: &str) -> Result<(PathBuf, bool), ContainerError>;
}

/// Where nokd cannot run containers: off Linux, or before they are ready.
#[derive(Debug, Clone, Default)]
pub struct Unsupported;

fn unsupported() -> ContainerError {
    ContainerError::Unavailable("this node cannot run containers".to_owned())
}

#[tonic::async_trait]
impl Containers for Unsupported {
    async fn pull(&self, _image: Reference) -> Result<Pulled, ContainerError> {
        Err(unsupported())
    }

    async fn run(&self, _spec: RunSpec) -> Result<u32, ContainerError> {
        Err(unsupported())
    }

    async fn list(&self) -> Vec<Info> {
        Vec::new()
    }

    async fn stop(&self, _id: &str, _timeout: Duration) -> Result<(), ContainerError> {
        Err(unsupported())
    }

    async fn remove(&self, _id: &str) -> Result<(), ContainerError> {
        Err(unsupported())
    }

    async fn log(&self, _id: &str) -> Result<(PathBuf, bool), ContainerError> {
        Err(unsupported())
    }
}
