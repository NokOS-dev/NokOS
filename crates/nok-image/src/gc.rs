//! Garbage collection (WBS 3.7, #105): the blobs and unpacked layers that
//! no image name and no container uses.
//!
//! Containers say which layers they use in `<container dir>/lowers`, which
//! [`write_lowers`] writes before their root filesystem is mounted, so that
//! this stays right across a restart of nokd. Hold
//! [`Store::gc_lock`] exclusively while collecting.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::config::parse_config;
use crate::digest::Digest;
use crate::limits;
use crate::manifest::{Parsed, parse_manifest};
use crate::store::{Removed, Store, StoreError, read_blob};
#[cfg(target_os = "linux")]
use crate::unpack::layers::{LayerError, Layers};

/// The file in a container's directory that lists its lowerdirs.
pub const LOWERS: &str = "lowers";
/// Longest `lowers` file read: 128 layers of long paths fit well under it.
const MAX_LOWERS: u64 = 256 << 10;

#[derive(Debug, thiserror::Error)]
pub enum GcError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("image {image}: {reason}")]
    Image { image: String, reason: String },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[cfg(target_os = "linux")]
    #[error(transparent)]
    Layer(#[from] LayerError),
}

/// What one collection removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Collected {
    pub blobs: Removed,
    pub layers: Removed,
    /// A container had no `lowers` file, so no layer was removed.
    pub layers_kept: bool,
}

/// Writes the lowerdirs of the container whose directory is `dir`, one per
/// line.
pub fn write_lowers(dir: &Path, lowers: &[PathBuf]) -> io::Result<()> {
    let mut text = Vec::new();
    for lower in lowers {
        text.extend_from_slice(lower.as_os_str().as_bytes());
        text.push(b'\n');
    }
    nok_common::fs::write_atomic(&dir.join(LOWERS), &text).map_err(io::Error::other)
}

/// The lowerdirs every container under `root` uses; `None` when one of them
/// has no `lowers` file. A missing `root` has no containers.
pub fn layers_in_use(root: &Path) -> io::Result<Option<HashSet<PathBuf>>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(HashSet::new())),
        Err(e) => return Err(e),
    };
    let mut used = HashSet::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path().join(LOWERS);
        let mut bytes = Vec::new();
        match fs::File::open(&path) {
            Ok(file) => {
                io::Read::read_to_end(&mut io::Read::take(file, MAX_LOWERS), &mut bytes)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        used.extend(
            bytes
                .split(|b| *b == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| PathBuf::from(OsStr::from_bytes(line))),
        );
    }
    Ok(Some(used))
}

/// The blobs and diff_ids the stored names point at.
pub fn kept(store: &Store) -> Result<(HashSet<Digest>, HashSet<Digest>), GcError> {
    let mut blobs = HashSet::new();
    let mut diff_ids = HashSet::new();
    for record in store.refs()? {
        let failed = |reason: String| GcError::Image {
            image: record.reference.clone(),
            reason,
        };
        let manifest = read_blob(store, &record.manifest, limits::MAX_MANIFEST as u64)?;
        let Parsed::Manifest(manifest) =
            parse_manifest(&manifest, None).map_err(|e| failed(e.to_string()))?
        else {
            return Err(failed("its manifest is an index".to_owned()));
        };
        let config = read_blob(store, &record.config, limits::MAX_CONFIG as u64)?;
        let config = parse_config(&config).map_err(|e| failed(e.to_string()))?;
        blobs.extend(manifest.layers.into_iter().map(|layer| layer.digest));
        blobs.extend([record.top, record.manifest, record.config]);
        diff_ids.extend(config.rootfs.diff_ids);
    }
    Ok((blobs, diff_ids))
}

/// Removes what no name and no container under `containers` uses. Any
/// image that cannot be read stops the collection: nothing it may use goes.
#[cfg(target_os = "linux")]
pub fn collect(store: &Store, layers: &Layers, containers: &Path) -> Result<Collected, GcError> {
    let (blobs, diff_ids) = kept(store)?;
    let in_use = layers_in_use(containers).map_err(|source| GcError::Io {
        context: format!("read {}", containers.display()),
        source,
    })?;
    let mut collected = Collected {
        blobs: store.retain_blobs(&blobs)?,
        ..Collected::default()
    };
    match in_use {
        Some(in_use) => collected.layers = layers.retain(&diff_ids, &in_use)?,
        None => collected.layers_kept = true,
    }
    Ok(collected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nok-gc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lowers_are_read_back_from_every_container() {
        let root = temp_dir("lowers");
        let (a, b) = (root.join("a"), root.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_lowers(&a, &[PathBuf::from("/l/1/fs"), PathBuf::from("/l/2/fs")]).unwrap();
        write_lowers(&b, &[PathBuf::from("/l/2/fs"), PathBuf::from("/l/3/fs")]).unwrap();
        fs::write(root.join("not-a-container"), b"").unwrap();
        let used = layers_in_use(&root).unwrap().unwrap();
        assert_eq!(used.len(), 3);
        assert!(used.contains(Path::new("/l/3/fs")));

        // A container without the file: no layer is known to be free.
        fs::create_dir_all(root.join("old")).unwrap();
        assert!(layers_in_use(&root).unwrap().is_none());
        assert!(
            layers_in_use(&root.join("missing"))
                .unwrap()
                .unwrap()
                .is_empty()
        );
        let _ = fs::remove_dir_all(&root);
    }
}
