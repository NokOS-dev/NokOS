//! What nokd keeps about each CRI container: `<root>/<id>/container.json`,
//! written before the runtime creates the container, so a restarted nokd
//! knows which of the containers it finds are kubelet's. The directory also
//! holds the files bound into the container (`resolv.conf`, `hostname`).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::v1;

/// Where the records are on a node.
pub const ROOT: &str = "/run/nok/cri/containers";
/// The record's file name in the container's directory.
pub const FILE: &str = "container.json";
/// Identifies a CRI container for vault recovery before it is published.
pub const PENDING: &str = "container.pending.json";

/// A kubelet mount, as `ContainerStatus` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountRecord {
    pub container_path: String,
    pub host_path: String,
    pub readonly: bool,
    #[serde(default)]
    pub recursive_read_only: bool,
    pub propagation: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub sandbox_id: String,
    pub name: String,
    pub attempt: u32,
    /// The image as kubelet named it, and its ID.
    pub image: String,
    pub image_id: String,
    /// Nanoseconds since the Unix epoch.
    pub created_at: i64,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
    /// The full path of the log, empty if kubelet gave none.
    pub log_path: String,
    pub mounts: Vec<MountRecord>,
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub stop_signal: i32,
    /// A standard input pipe that `Attach` writes (WBS 3.11).
    pub stdin: bool,
    /// Closed when the first attach that wrote it ends.
    #[serde(default)]
    pub stdin_once: bool,
    /// Asked for; the container still gets pipes, not a pty (#113).
    pub tty: bool,
}

impl Record {
    pub fn metadata(&self) -> v1::ContainerMetadata {
        v1::ContainerMetadata {
            name: self.name.clone(),
            attempt: self.attempt,
        }
    }

    pub fn image_spec(&self) -> v1::ImageSpec {
        v1::ImageSpec {
            image: self.image.clone(),
            ..v1::ImageSpec::default()
        }
    }

    pub fn cri_mounts(&self) -> Vec<v1::Mount> {
        self.mounts
            .iter()
            .map(|m| v1::Mount {
                container_path: m.container_path.clone(),
                host_path: m.host_path.clone(),
                readonly: m.readonly,
                recursive_read_only: m.recursive_read_only,
                propagation: m.propagation,
                ..v1::Mount::default()
            })
            .collect()
    }

    pub fn user(&self) -> v1::ContainerUser {
        v1::ContainerUser {
            linux: Some(v1::LinuxContainerUser {
                uid: i64::from(self.uid),
                gid: i64::from(self.gid),
                supplemental_groups: self.groups.iter().map(|g| i64::from(*g)).collect(),
            }),
        }
    }

    /// Writes the record into its directory under `root`.
    pub fn save(&self, root: &Path) -> io::Result<()> {
        self.write(root, FILE)
    }

    pub(crate) fn stage(&self, root: &Path) -> io::Result<()> {
        self.write(root, PENDING)
    }

    pub(crate) fn publish(&self, root: &Path) -> io::Result<()> {
        let dir = root.join(&self.id);
        fs::rename(dir.join(PENDING), dir.join(FILE))
    }

    fn write(&self, root: &Path, name: &str) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        nok_common::fs::write_atomic(&root.join(&self.id).join(name), &json)
            .map_err(io::Error::other)
    }
}

/// Reads every record under `root`; directories without a readable one are
/// returned as orphans. A missing root is empty.
pub fn scan(root: &Path) -> io::Result<(Vec<Record>, Vec<String>)> {
    let mut records = Vec::new();
    let mut orphans = Vec::new();
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((records, orphans)),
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
            Some(record) => records.push(record),
            None => orphans.push(id),
        }
    }
    records.sort_by_key(|r| r.created_at);
    Ok((records, orphans))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn record(id: &str, sandbox: &str, name: &str) -> Record {
        Record {
            id: id.to_owned(),
            sandbox_id: sandbox.to_owned(),
            name: name.to_owned(),
            attempt: 0,
            image: "nginx".into(),
            image_id: "sha256:abc".into(),
            created_at: 1,
            labels: [("app".to_owned(), "web".to_owned())].into(),
            annotations: BTreeMap::new(),
            log_path: String::new(),
            mounts: vec![MountRecord {
                container_path: "/data".into(),
                host_path: "/var/lib/data".into(),
                readonly: true,
                recursive_read_only: true,
                propagation: 0,
            }],
            uid: 1000,
            gid: 1000,
            groups: vec![33],
            stop_signal: 15,
            stdin: false,
            stdin_once: false,
            tty: false,
        }
    }

    #[test]
    fn records_are_saved_and_found_again() {
        let root = std::env::temp_dir().join(format!("nok-cri-crecord-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a")).expect("dir a");
        fs::create_dir_all(root.join("orphan")).expect("dir orphan");
        let a = record("a", "s", "web");
        a.save(&root).expect("save");
        let (records, orphans) = scan(&root).expect("scan");
        assert_eq!(records, vec![a.clone()]);
        assert_eq!(orphans, vec!["orphan".to_owned()]);
        assert_eq!(a.cri_mounts()[0].container_path, "/data");
        assert!(a.cri_mounts()[0].recursive_read_only);

        let mut old = serde_json::to_value(&a).unwrap();
        old["mounts"][0]
            .as_object_mut()
            .unwrap()
            .remove("recursive_read_only");
        let old: Record = serde_json::from_value(old).unwrap();
        assert!(!old.cri_mounts()[0].recursive_read_only);
        assert_eq!(a.user().linux.expect("linux").supplemental_groups, vec![33]);
        let _ = fs::remove_dir_all(&root);
        assert!(scan(&root).expect("missing root").0.is_empty());
    }
}
