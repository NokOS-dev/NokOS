//! What nokd keeps about each sandbox: `<sandbox dir>/sandbox.json`.
//!
//! It sits next to the pinned namespaces in the sandbox's directory under
//! `/run/nok/sandboxes`, so a restarted nokd finds both, and a reboot clears
//! both.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::v1::{self, NamespaceMode, PodSandboxState};

/// The record's file name in the sandbox directory.
pub const FILE: &str = "sandbox.json";

/// How a sandbox's containers share a namespace (CRI `NamespaceMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The sandbox's own, shared by its containers.
    Pod,
    /// One for each container.
    Container,
    /// The host's.
    Node,
}

impl Mode {
    pub fn to_cri(self) -> i32 {
        match self {
            Mode::Pod => NamespaceMode::Pod as i32,
            Mode::Container => NamespaceMode::Container as i32,
            Mode::Node => NamespaceMode::Node as i32,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxState {
    Ready,
    NotReady,
}

impl SandboxState {
    pub fn to_cri(self) -> i32 {
        match self {
            SandboxState::Ready => PodSandboxState::SandboxReady as i32,
            SandboxState::NotReady => PodSandboxState::SandboxNotready as i32,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub attempt: u32,
    pub state: SandboxState,
    /// Nanoseconds since the Unix epoch.
    pub created_at: i64,
    pub network: Mode,
    pub ipc: Mode,
    pub pid: Mode,
    pub hostname: Option<String>,
    pub log_directory: String,
    /// The Pod cgroup kubelet made; containers go below it (WBS 3.8).
    pub cgroup_parent: String,
    pub runtime_handler: String,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
}

impl Record {
    /// Whether this is the same Pod attempt as `other`; kubelet must not run
    /// one twice.
    pub fn same_pod(&self, other: &Record) -> bool {
        self.name == other.name
            && self.namespace == other.namespace
            && self.uid == other.uid
            && self.attempt == other.attempt
    }

    pub fn metadata(&self) -> v1::PodSandboxMetadata {
        v1::PodSandboxMetadata {
            name: self.name.clone(),
            uid: self.uid.clone(),
            namespace: self.namespace.clone(),
            attempt: self.attempt,
        }
    }

    pub fn to_cri(&self) -> v1::PodSandbox {
        v1::PodSandbox {
            id: self.id.clone(),
            metadata: Some(self.metadata()),
            state: self.state.to_cri(),
            created_at: self.created_at,
            labels: self.labels.clone().into_iter().collect(),
            annotations: self.annotations.clone().into_iter().collect(),
            runtime_handler: self.runtime_handler.clone(),
        }
    }

    pub fn status(&self) -> v1::PodSandboxStatus {
        v1::PodSandboxStatus {
            id: self.id.clone(),
            metadata: Some(self.metadata()),
            state: self.state.to_cri(),
            created_at: self.created_at,
            // The CNI executor fills in the Pod IP (WBS 3.6).
            network: Some(v1::PodSandboxNetworkStatus::default()),
            linux: Some(v1::LinuxPodSandboxStatus {
                namespaces: Some(v1::Namespace {
                    options: Some(v1::NamespaceOption {
                        network: self.network.to_cri(),
                        pid: self.pid.to_cri(),
                        ipc: self.ipc.to_cri(),
                        ..Default::default()
                    }),
                }),
            }),
            labels: self.labels.clone().into_iter().collect(),
            annotations: self.annotations.clone().into_iter().collect(),
            runtime_handler: self.runtime_handler.clone(),
        }
    }

    /// Writes the record into its sandbox directory under `root`.
    pub fn save(&self, root: &Path) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        nok_common::fs::write_atomic(&root.join(&self.id).join(FILE), &json)
            .map_err(io::Error::other)
    }
}

/// What a scan of the sandbox root found.
#[derive(Debug, Default)]
pub struct Found {
    pub records: Vec<Record>,
    /// Sandbox directories without a readable record: nokd stopped between
    /// creating the namespaces and writing the record.
    pub orphans: Vec<String>,
}

/// Reads every record under `root`. A missing root is empty.
pub fn scan(root: &Path) -> io::Result<Found> {
    let mut found = Found::default();
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let record = fs::read(entry.path().join(FILE))
            .ok()
            .and_then(|json| serde_json::from_slice::<Record>(&json).ok())
            .filter(|record| record.id == id);
        match record {
            Some(record) => found.records.push(record),
            None => found.orphans.push(id),
        }
    }
    found.records.sort_by_key(|r| r.created_at);
    found.orphans.sort();
    Ok(found)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn record(id: &str) -> Record {
        Record {
            id: id.to_owned(),
            name: "web".into(),
            namespace: "default".into(),
            uid: "u1".into(),
            attempt: 0,
            state: SandboxState::Ready,
            created_at: 1,
            network: Mode::Pod,
            ipc: Mode::Pod,
            pid: Mode::Container,
            hostname: Some("web".into()),
            log_directory: String::new(),
            cgroup_parent: String::new(),
            runtime_handler: String::new(),
            labels: [("app".to_owned(), "web".to_owned())].into(),
            annotations: BTreeMap::new(),
        }
    }

    #[test]
    fn records_are_saved_and_found_again() {
        let root = std::env::temp_dir().join(format!("nok-cri-record-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a")).expect("dir a");
        fs::create_dir_all(root.join("orphan")).expect("dir orphan");
        record("a").save(&root).expect("save");
        let found = scan(&root).expect("scan");
        assert_eq!(found.records, vec![record("a")]);
        assert_eq!(found.orphans, vec!["orphan".to_owned()]);
        let _ = fs::remove_dir_all(&root);
        assert!(scan(&root).expect("missing root").records.is_empty());
    }

    #[test]
    fn status_reports_the_namespace_modes() {
        let status = record("a").status();
        let options = status
            .linux
            .and_then(|l| l.namespaces)
            .and_then(|n| n.options)
            .expect("options");
        assert_eq!(options.network(), NamespaceMode::Pod);
        assert_eq!(options.pid(), NamespaceMode::Container);
        assert_eq!(status.state, PodSandboxState::SandboxReady as i32);
    }
}
