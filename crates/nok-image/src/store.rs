//! Content store: blobs named by their digest (#66).
//!
//! ```text
//! /var/lib/nok/images/
//!   layout                 format version
//!   blobs/sha256/<hex>     content, checked before it gets its name
//!   blobs/sha512/<hex>
//!   ingest/                blobs being written; emptied when opened
//!   refs/                  image name -> digests (WBS 2.4, later commit)
//! ```
//!
//! A blob is written to `ingest/` while its digest and size are computed,
//! and renamed into `blobs/` only when both match. Readers never see a
//! partial or wrong blob. Only nokd uses the store.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::digest::{Algorithm, Digest, Hasher};

/// Where nokd keeps images (STATE partition, #66 decision 1).
pub const ROOT: &str = "/var/lib/nok/images";
/// Version of the layout above.
pub const LAYOUT_VERSION: &str = "1";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("image store layout {0:?} is not supported (1)")]
    Layout(String),
    #[error("blob {expected} is {got} bytes, expected {size}")]
    Size {
        expected: Digest,
        size: u64,
        got: u64,
    },
    #[error("blob content is {got}, expected {expected}")]
    Mismatch { expected: Digest, got: Digest },
}

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> StoreError {
    let context = context.into();
    move |source| StoreError::Io { context, source }
}

#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    next: AtomicU64,
}

impl Store {
    /// Opens the store at `root`, making it if needed, and removes what an
    /// earlier run left in `ingest/`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = root.into();
        for dir in ["blobs/sha256", "blobs/sha512", "ingest", "refs"] {
            let path = root.join(dir);
            fs::create_dir_all(&path).map_err(io_error(format!("create {}", path.display())))?;
        }
        let layout = root.join("layout");
        match fs::read_to_string(&layout) {
            Ok(version) if version.trim() == LAYOUT_VERSION => {}
            Ok(other) => return Err(StoreError::Layout(other.trim().to_owned())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                nok_common::fs::write_atomic(&layout, LAYOUT_VERSION.as_bytes()).map_err(|e| {
                    StoreError::Io {
                        context: format!("write {}", layout.display()),
                        source: io::Error::other(e),
                    }
                })?;
            }
            Err(e) => return Err(io_error(format!("read {}", layout.display()))(e)),
        }
        let ingest = root.join("ingest");
        let entries =
            fs::read_dir(&ingest).map_err(io_error(format!("read {}", ingest.display())))?;
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
        Ok(Self {
            root,
            next: AtomicU64::new(0),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the blob `digest` is, whether or not it is there.
    pub fn blob_path(&self, digest: &Digest) -> PathBuf {
        self.root
            .join("blobs")
            .join(digest.algorithm().name())
            .join(digest.encoded())
    }

    pub fn contains(&self, digest: &Digest) -> bool {
        self.blob_path(digest).is_file()
    }

    /// Starts writing the blob `expected` of `size` bytes.
    pub fn ingest(&self, expected: &Digest, size: u64) -> Result<Ingest<'_>, StoreError> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let temporary = self.root.join("ingest").join(format!(
            "{}-{}-{n}",
            expected.encoded(),
            std::process::id()
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(io_error(format!("create {}", temporary.display())))?;
        Ok(Ingest {
            store: self,
            file: Some(file),
            temporary,
            hasher: Some(Hasher::new(expected.algorithm())),
            expected: expected.clone(),
            size,
            written: 0,
        })
    }

    /// Writes a whole blob, such as a manifest or a config.
    pub fn put(&self, expected: &Digest, bytes: &[u8]) -> Result<(), StoreError> {
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let mut ingest = self.ingest(expected, size)?;
        ingest
            .write_all(bytes)
            .map_err(io_error(format!("write {expected}")))?;
        ingest.commit()
    }
}

/// A blob being written; dropped without [`Ingest::commit`], it is removed.
#[derive(Debug)]
pub struct Ingest<'a> {
    store: &'a Store,
    file: Option<File>,
    temporary: PathBuf,
    hasher: Option<Hasher>,
    expected: Digest,
    size: u64,
    written: u64,
}

impl Write for Ingest<'_> {
    /// Refuses to go past the expected size: a registry cannot fill the disk
    /// with more than it announced.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if self.written.saturating_add(len) > self.size {
            return Err(io::Error::other(format!(
                "blob {} is larger than {} bytes",
                self.expected, self.size
            )));
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("ingest closed"))?;
        let n = file.write(buf)?;
        if let Some(hasher) = self.hasher.as_mut() {
            hasher.update(buf.get(..n).unwrap_or_default());
        }
        self.written = self
            .written
            .saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl Ingest<'_> {
    /// Checks size and digest, then gives the blob its name. Another writer
    /// may have stored the same blob first; that is fine.
    pub fn commit(mut self) -> Result<(), StoreError> {
        let file = self.file.take();
        let hasher = self.hasher.take();
        if self.written != self.size {
            return Err(StoreError::Size {
                expected: self.expected.clone(),
                size: self.size,
                got: self.written,
            });
        }
        let got = hasher.map_or_else(|| Hasher::new(Algorithm::Sha256).finish(), Hasher::finish);
        if got != self.expected {
            return Err(StoreError::Mismatch {
                expected: self.expected.clone(),
                got,
            });
        }
        if let Some(file) = file {
            file.sync_all()
                .map_err(io_error(format!("sync {}", self.temporary.display())))?;
        }
        let target = self.store.blob_path(&self.expected);
        fs::rename(&self.temporary, &target)
            .map_err(io_error(format!("store {}", target.display())))?;
        if let Some(parent) = target.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

impl Drop for Ingest<'_> {
    fn drop(&mut self) {
        // After a successful commit the temporary name is gone already.
        let _ = fs::remove_file(&self.temporary);
    }
}

/// Reads a whole blob of at most `max` bytes, checking it against its digest.
pub fn read_blob(store: &Store, digest: &Digest, max: u64) -> Result<Vec<u8>, StoreError> {
    let path = store.blob_path(digest);
    let file = File::open(&path).map_err(io_error(format!("open {}", path.display())))?;
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io_error(format!("read {}", path.display())))?;
    let got_size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if got_size > max {
        return Err(StoreError::Size {
            expected: digest.clone(),
            size: max,
            got: got_size,
        });
    }
    let got = Digest::of(digest.algorithm(), &bytes);
    if &got != digest {
        return Err(StoreError::Mismatch {
            expected: digest.clone(),
            got,
        });
    }
    Ok(bytes)
}
