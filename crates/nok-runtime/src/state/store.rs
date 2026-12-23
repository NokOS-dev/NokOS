//! The directory of state files: one `<id>.json` per container.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use nok_common::fs::{AtomicWriteError, write_atomic};

use super::{ContainerState, MAX_SIZE, StateError, decode, encode};
use crate::config::check_id;

const SUFFIX: &str = ".json";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Write(#[from] AtomicWriteError),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> StoreError {
    let context = context.into();
    move |source| StoreError::Io { context, source }
}

/// A file that could not be read back. Its container is left alone: nokd
/// does not touch what it cannot identify.
#[derive(Debug)]
pub struct Broken {
    /// The file name.
    pub name: String,
    pub error: StoreError,
}

/// Everything in the directory.
#[derive(Debug, Default)]
pub struct Loaded {
    pub states: Vec<ContainerState>,
    pub broken: Vec<Broken>,
}

impl Loaded {
    /// Whether a file named after `id` exists, readable or not.
    pub fn has(&self, id: &str) -> bool {
        let name = format!("{id}{SUFFIX}");
        self.states.iter().any(|s| s.id == id) || self.broken.iter().any(|b| b.name == name)
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, id: &str) -> Result<PathBuf, StoreError> {
        check_id(id).map_err(|e| StateError::Field {
            field: "id",
            why: e.to_string(),
        })?;
        Ok(self.dir.join(format!("{id}{SUFFIX}")))
    }

    /// Replaces the container's file atomically.
    pub fn write(&self, state: &ContainerState) -> Result<(), StoreError> {
        let bytes = encode(state)?;
        let path = self.path(&state.id)?;
        fs::create_dir_all(&self.dir)
            .map_err(io_error(format!("create {}", self.dir.display())))?;
        write_atomic(&path, &bytes)?;
        Ok(())
    }

    /// The container's state; `None` if it has no file.
    pub fn read(&self, id: &str) -> Result<Option<ContainerState>, StoreError> {
        let path = self.path(id)?;
        match read_limited(&path) {
            Ok(bytes) => {
                let state = decode(&bytes)?;
                same_id(&state, id)?;
                Ok(Some(state))
            }
            Err(StoreError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Removes the container's file; quiet if there is none.
    pub fn remove(&self, id: &str) -> Result<(), StoreError> {
        let path = self.path(id)?;
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(io_error(format!("remove {}", path.display()))(e))
            }
            _ => Ok(()),
        }
    }

    /// Reads every file. Temporary files left by an interrupted write are
    /// removed; a missing directory holds nothing.
    pub fn load(&self) -> Result<Loaded, StoreError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Loaded::default()),
            Err(e) => return Err(io_error(format!("read {}", self.dir.display()))(e)),
        };
        let mut loaded = Loaded::default();
        for entry in entries {
            let entry = entry.map_err(io_error(format!("read {}", self.dir.display())))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // write_atomic's temporary files: `.<id>.json.tmp.<pid>.<sequence>`
            // (also the legacy names without a sequence).
            if name.starts_with('.') && name.contains(".tmp.") {
                let _ = fs::remove_file(entry.path());
                continue;
            }
            let Some(id) = name.strip_suffix(SUFFIX) else {
                continue;
            };
            match self.read(id) {
                Ok(Some(state)) => loaded.states.push(state),
                // Removed meanwhile.
                Ok(None) => {}
                Err(error) => loaded.broken.push(Broken { name, error }),
            }
        }
        loaded.states.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(loaded)
    }
}

/// The file's bytes, refusing more than [`MAX_SIZE`] without reading them all.
fn read_limited(path: &Path) -> Result<Vec<u8>, StoreError> {
    let file = fs::File::open(path).map_err(io_error(format!("open {}", path.display())))?;
    let mut bytes = Vec::new();
    let limit = u64::try_from(MAX_SIZE)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(io_error(format!("read {}", path.display())))?;
    if bytes.len() > MAX_SIZE {
        return Err(StateError::TooLarge(bytes.len()).into());
    }
    Ok(bytes)
}

fn same_id(state: &ContainerState, id: &str) -> Result<(), StateError> {
    if state.id == id {
        Ok(())
    } else {
        Err(StateError::Field {
            field: "id",
            why: format!("{:?} in the file named after {id:?}", state.id),
        })
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
