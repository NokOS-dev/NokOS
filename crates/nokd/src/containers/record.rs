//! What nokd keeps about a debug container besides the runtime's state file:
//! the image and command, for `ps` after a restart (issue #82 §2). One JSON
//! file per container in [`DIR`], written atomically; `/run` is gone after a
//! reboot, like the containers.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Network;

pub const DIR: &str = "/run/nok/debug";
/// Far larger than any record (the command is limited by the request).
const MAX_RECORD: u64 = 4 << 20;
const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    pub image: String,
    pub command: Vec<String>,
    pub network: Network,
}

impl Record {
    pub fn new(image: String, command: Vec<String>, network: Network) -> Self {
        Self {
            version: VERSION,
            image,
            command,
            network,
        }
    }
}

/// The records in a directory.
#[derive(Debug, Clone)]
pub struct Records {
    dir: PathBuf,
}

impl Records {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// IDs are checked before they get here (nok-runtime `check_id`).
    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    pub fn write(&self, id: &str, record: &Record) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let json = serde_json::to_vec(record).map_err(io::Error::other)?;
        nok_common::fs::write_atomic(&self.path(id), &json).map_err(io::Error::other)
    }

    /// `None` if there is none or it cannot be read.
    pub fn read(&self, id: &str) -> Option<Record> {
        read(&self.path(id))
    }

    pub fn remove(&self, id: &str) -> io::Result<()> {
        match fs::remove_file(self.path(id)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// IDs of every record file.
    pub fn ids(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|name| name.strip_suffix(".json").map(str::to_owned))
            .collect()
    }
}

fn read(path: &Path) -> Option<Record> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_RECORD)
        .read_to_end(&mut bytes)
        .ok()?;
    let record: Record = serde_json::from_slice(&bytes).ok()?;
    (record.version == VERSION).then_some(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_written_read_listed_and_removed() {
        let dir = std::env::temp_dir().join(format!("nokd-records-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let records = Records::new(&dir);
        assert_eq!(records.read("a"), None);
        assert!(records.ids().is_empty());
        let record = Record::new(
            "docker.io/library/busybox:1".into(),
            vec!["sh".into()],
            Network::Host,
        );
        records.write("a", &record).unwrap();
        assert_eq!(records.read("a"), Some(record));
        assert_eq!(records.ids(), ["a"]);
        fs::write(dir.join("b.json"), "{").unwrap();
        assert_eq!(records.read("b"), None);
        records.remove("a").unwrap();
        records.remove("a").unwrap();
        assert_eq!(records.read("a"), None);
        fs::remove_dir_all(&dir).unwrap();
    }
}
