//! Container configuration: the part of the OCI runtime spec that NokOS runs.
//!
//! Field names follow the OCI `config.json`, so a configuration can be written
//! out and given to runc for comparison. Fields NokOS does not implement are
//! not in these types, so reading a `config.json` that has one fails
//! (`deny_unknown_fields`): an unknown security setting is never ignored.

use serde::{Deserialize, Serialize};

/// OCI runtime spec version these types follow.
pub const OCI_VERSION: &str = "1.2.0";

/// Longest container ID.
pub const MAX_ID: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    pub oci_version: String,
    pub process: Process,
    pub root: Root,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    pub linux: Linux,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Process {
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub user: User,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_gids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Root {
    /// Absolute path on the host.
    pub path: String,
    #[serde(default)]
    pub readonly: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Mount {
    /// Absolute path inside the container.
    pub destination: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Linux {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<Namespace>,
    /// Relative to the cgroup v2 root, such as `/nok/<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroups_path: Option<String>,
}

/// A new namespace. Joining an existing one (`path`) comes with Pod
/// sandboxes (Phase 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Namespace {
    #[serde(rename = "type")]
    pub typ: NamespaceType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NamespaceType {
    Pid,
    Network,
    Mount,
    Ipc,
    Uts,
    Cgroup,
}

/// Why a configuration or ID is refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("container ID {0:?}: use 1 to {MAX_ID} of A-Z a-z 0-9 _ . -, not . or ..")]
    Id(String),
    #[error("ociVersion {0:?} is not 1.x")]
    Version(String),
    #[error("process.args is empty")]
    NoArgs,
    #[error("{field} {path:?} must be an absolute path without ..")]
    Path { field: &'static str, path: String },
    #[error("environment entry {0:?} has no =")]
    Env(String),
    #[error("namespace {0:?} is listed twice")]
    DuplicateNamespace(NamespaceType),
    #[error("a mount namespace is required")]
    NoMountNamespace,
    #[error("hostname needs a UTS namespace")]
    HostnameWithoutUts,
    #[error("hostname {0:?} is not 1 to 64 bytes of letters, digits, - and .")]
    Hostname(String),
    #[error("mount {destination}: {reason}")]
    Mount { destination: String, reason: String },
}

/// Checks a container ID: it becomes a directory and a cgroup name.
pub fn check_id(id: &str) -> Result<(), ConfigError> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(ConfigError::Id(id.to_owned()))
    }
}
