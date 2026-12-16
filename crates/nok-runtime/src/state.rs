//! Container state files (WBS 2.11, ADR-007).
//!
//! nokd keeps one file per container in [`DIR`]
//! (`/run/nok/state/containers/<id>.json`) and replaces it atomically whenever
//! the container changes. A restarted nokd reads them back to find its
//! containers. A file comes from an earlier process and may be damaged, so
//! [`decode`] checks every field and never panics: it is a fuzz target.
//! [`Store`] reads and writes the directory.

mod store;

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

pub use store::{Broken, Loaded, Store, StoreError};

use crate::config::check_id;

/// Where nokd keeps container state files. `/run` is in memory: after a
/// reboot there are no containers to find again.
pub const DIR: &str = "/run/nok/state/containers";
/// The format written by this version of nokd.
pub const VERSION: u32 = 1;
/// Larger files are refused before parsing.
pub const MAX_SIZE: usize = 64 * 1024;
/// Most vault keys one container may hold.
pub const MAX_KEYS: usize = 16;
/// Longest vault key, as in the vault protocol (ADR-016).
pub const MAX_KEY: usize = 128;
/// Longest log path, as Linux's `PATH_MAX`.
pub const MAX_LOG_PATH: usize = 4096;

/// How a container's process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exit {
    Code(i32),
    Signal(i32),
    /// It ended while nokd was not running and nok-init kept no record of it.
    /// CRI reports 255, as containerd does.
    Unknown,
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Exit::Code(code) => write!(f, "exit code {code}"),
            Exit::Signal(signal) => write!(f, "signal {signal}"),
            Exit::Unknown => f.write_str("unknown exit"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Ready, waiting to be started.
    Created,
    Running,
    Stopped,
}

/// What nokd needs to find a container again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerState {
    pub version: u32,
    pub id: String,
    /// The container's first process, as seen from the host.
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat`: with `pid`, it tells this process from
    /// a later one with the same number (ADR-016).
    pub start_time: u64,
    /// Unix times in seconds.
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<u64>,
    /// Path in the cgroup hierarchy, such as `/nok/<id>`.
    pub cgroup: String,
    pub status: Status,
    /// Set exactly when `status` is [`Status::Stopped`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<Exit>,
    #[serde(default)]
    pub oom_killed: bool,
    /// Keys under which nok-init's vault holds this container's descriptors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vault_keys: Vec<String>,
    /// The log file its output goes to (WBS 2.12): a restarted nokd goes on
    /// writing it. Absent in files of nokd before 2.12, which this version
    /// still reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StateError {
    #[error("state file of {0} bytes is over {MAX_SIZE}")]
    TooLarge(usize),
    #[error("state file is not valid: {0}")]
    Syntax(String),
    #[error("state file version {0}; this nokd reads {VERSION}")]
    Version(u32),
    #[error("state field {field}: {why}")]
    Field { field: &'static str, why: String },
}

fn field(field: &'static str, why: impl Into<String>) -> StateError {
    StateError::Field {
        field,
        why: why.into(),
    }
}

/// Only the version, read first so that a later format is reported as such.
#[derive(Deserialize)]
struct Head {
    version: u32,
}

/// Parses and checks a state file.
pub fn decode(bytes: &[u8]) -> Result<ContainerState, StateError> {
    if bytes.len() > MAX_SIZE {
        return Err(StateError::TooLarge(bytes.len()));
    }
    let head: Head =
        serde_json::from_slice(bytes).map_err(|e| StateError::Syntax(e.to_string()))?;
    if head.version != VERSION {
        return Err(StateError::Version(head.version));
    }
    let state: ContainerState =
        serde_json::from_slice(bytes).map_err(|e| StateError::Syntax(e.to_string()))?;
    state.validate()?;
    Ok(state)
}

/// Writes a state file; [`decode`] reads it back unchanged.
pub fn encode(state: &ContainerState) -> Result<Vec<u8>, StateError> {
    state.validate()?;
    serde_json::to_vec_pretty(state).map_err(|e| StateError::Syntax(e.to_string()))
}

impl ContainerState {
    pub fn validate(&self) -> Result<(), StateError> {
        if self.version != VERSION {
            return Err(StateError::Version(self.version));
        }
        check_id(&self.id).map_err(|e| field("id", e.to_string()))?;
        if self.pid == 0 || i32::try_from(self.pid).is_err() {
            return Err(field("pid", format!("{} is not a process ID", self.pid)));
        }
        if !below_root(&self.cgroup) {
            return Err(field(
                "cgroup",
                format!("{:?} is not an absolute path below the root", self.cgroup),
            ));
        }
        match (self.status, self.exit) {
            (Status::Stopped, None) => return Err(field("exit", "missing for stopped")),
            (Status::Created | Status::Running, Some(_)) => {
                return Err(field("exit", "set before the container stopped"));
            }
            _ => {}
        }
        if self.status == Status::Created && self.started.is_some() {
            return Err(field("started", "set for a container not started"));
        }
        if self.vault_keys.len() > MAX_KEYS {
            return Err(field(
                "vault_keys",
                format!("{} keys, at most {MAX_KEYS}", self.vault_keys.len()),
            ));
        }
        if let Some(key) = self
            .vault_keys
            .iter()
            .find(|k| k.is_empty() || k.len() > MAX_KEY)
        {
            return Err(field(
                "vault_keys",
                format!("a key of {} bytes, not 1 to {MAX_KEY}", key.len()),
            ));
        }
        if let Some(path) = &self.log_path
            && (path.len() > MAX_LOG_PATH || !below_root(path))
        {
            return Err(field(
                "log_path",
                format!("{path:?} is not an absolute path of at most {MAX_LOG_PATH} bytes"),
            ));
        }
        Ok(())
    }
}

/// An absolute path of normal components, at least one: joined to a root
/// (such as the cgroup hierarchy's) it stays below it.
pub(crate) fn below_root(path: &str) -> bool {
    let path = Path::new(path);
    let mut components = path.components();
    components.next() == Some(Component::RootDir)
        && path.components().count() > 1
        && components.all(|c| matches!(c, Component::Normal(_)))
}

#[cfg(test)]
mod tests;
