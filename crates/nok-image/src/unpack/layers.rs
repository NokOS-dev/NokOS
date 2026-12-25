//! Unpacked layers, one directory per diff_id, shared by every image that
//! has the layer (#73 decision 5). Linux only.
//!
//! ```text
//! <store>/layers/sha256/<diff_id>/fs     the layer, an overlayfs lowerdir
//! <store>/layers/sha256/<diff_id>/done   published with the layer
//! <store>/layers/tmp/<name>/             being unpacked
//! ```
//!
//! A layer is unpacked in `tmp/`, checked against its diff_id, synced and
//! marked complete and renamed into place in one step. A directory without
//! `done` (from an older writer) is unpacked again. [`Layers::retain`]
//! removes the layers no image or container uses (WBS 3.7).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fd::AsFd;

use super::apply::{Options, UnpackError, apply};
use super::stream::{MAX_UNPACKED, Measured, decode};
use crate::config::{ConfigError, parse_config};
use crate::digest::{Algorithm, Digest};
use crate::limits;
use crate::manifest::{Descriptor, ManifestError, Parsed, layer_compression, parse_manifest};
use crate::store::{ImageRecord, Removed, Store, StoreError, read_blob};

const DONE: &str = "done";

#[derive(Debug, thiserror::Error)]
pub enum LayerError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("layer {layer}: {source}")]
    Unpack {
        layer: Digest,
        #[source]
        source: UnpackError,
    },
    #[error("layer {layer} unpacks to {got}, the image config says {expected}")]
    DiffId {
        layer: Digest,
        expected: Digest,
        got: Digest,
    },
    #[error("layer {0} is not a known layer type")]
    MediaType(String),
    #[error("the image has {layers} layers and {diff_ids} diff_ids")]
    Count { layers: usize, diff_ids: usize },
    #[error("{0} is an index, not an image manifest")]
    NotAnImage(Digest),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error(transparent)]
    Config(#[from] ConfigError),
}

fn io_error(context: impl std::fmt::Display) -> impl FnOnce(io::Error) -> LayerError {
    let context = context.to_string();
    move |source| LayerError::Io { context, source }
}

/// The unpacked layers next to a [`Store`].
#[derive(Debug)]
pub struct Layers {
    root: PathBuf,
    options: Options,
}

static NEXT: AtomicU64 = AtomicU64::new(0);

impl Layers {
    /// `<store>/layers`, made if missing.
    pub fn open(store: &Store, options: Options) -> Result<Self, LayerError> {
        let root = store.root().join("layers");
        for dir in ["sha256", "sha512", "tmp"] {
            let path = root.join(dir);
            fs::create_dir_all(&path).map_err(io_error(path.display()))?;
        }
        Ok(Self { root, options })
    }

    fn dir(&self, diff_id: &Digest) -> PathBuf {
        self.root
            .join(diff_id.algorithm().name())
            .join(diff_id.encoded())
    }

    /// The lowerdir of the layer with this diff_id.
    pub fn path(&self, diff_id: &Digest) -> PathBuf {
        self.dir(diff_id).join("fs")
    }

    /// Whether the layer is unpacked whole.
    pub fn contains(&self, diff_id: &Digest) -> bool {
        self.dir(diff_id).join(DONE).is_file()
    }

    /// Unpacks the layer blob `layer` from `store`, unless it already is.
    /// Returns its lowerdir.
    pub fn unpack(
        &self,
        store: &Store,
        layer: &Descriptor,
        diff_id: &Digest,
    ) -> Result<PathBuf, LayerError> {
        if self.contains(diff_id) {
            return Ok(self.path(diff_id));
        }
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp =
            self.root
                .join("tmp")
                .join(format!("{}-{}-{n}", diff_id.encoded(), std::process::id()));
        let result = self.unpack_in(store, layer, diff_id, &tmp);
        if tmp.exists() {
            // Best effort: what is left of a failed unpack. Never follows links.
            let _ = fs::remove_dir_all(&tmp);
        }
        result
    }

    fn unpack_in(
        &self,
        store: &Store,
        layer: &Descriptor,
        diff_id: &Digest,
        tmp: &Path,
    ) -> Result<PathBuf, LayerError> {
        let compression = layer_compression(&layer.media_type)
            .ok_or_else(|| LayerError::MediaType(layer.media_type.clone()))?;
        let fs_dir = tmp.join("fs");
        fs::create_dir_all(&fs_dir).map_err(io_error(fs_dir.display()))?;
        let root = File::open(&fs_dir).map_err(io_error(fs_dir.display()))?;
        let blob_path = store.blob_path(&layer.digest);
        let blob = File::open(&blob_path).map_err(io_error(blob_path.display()))?;
        let mut tar = Measured::new(decode(compression, blob), MAX_UNPACKED);
        let unpack_error = |source| LayerError::Unpack {
            layer: layer.digest.clone(),
            source,
        };
        apply(root.as_fd(), &mut tar, self.options).map_err(unpack_error)?;
        let (got, _) = tar
            .finish()
            .map_err(io_error(format_args!("layer {}", layer.digest)))?;
        if &got != diff_id {
            return Err(LayerError::DiffId {
                layer: layer.digest.clone(),
                expected: diff_id.clone(),
                got,
            });
        }
        rustix::fs::syncfs(&root).map_err(|e| io_error(fs_dir.display())(e.into()))?;

        // Publish the completion marker together with the layer. Otherwise
        // another pull can mistake the newly renamed directory for a crash
        // leftover and remove it while this pull is writing its marker.
        nok_common::fs::write_atomic(&tmp.join(DONE), diff_id.to_string().as_bytes()).map_err(
            |e| LayerError::Io {
                context: tmp.display().to_string(),
                source: io::Error::other(e),
            },
        )?;
        // Serialize only publication and recovery of old incomplete layers.
        // The directory lock also covers independently opened Layers objects.
        let publication = File::open(&self.root).map_err(io_error(self.root.display()))?;
        publication.lock().map_err(io_error(self.root.display()))?;
        let dir = self.dir(diff_id);
        if self.contains(diff_id) {
            return Ok(self.path(diff_id));
        }
        if dir.exists() {
            // Left by an older writer that crashed before writing `done`.
            fs::remove_dir_all(&dir).map_err(io_error(dir.display()))?;
        }
        fs::rename(tmp, &dir).map_err(io_error(dir.display()))?;
        let parent = self.root.join(diff_id.algorithm().name());
        File::open(&parent)
            .and_then(|dir| dir.sync_all())
            .map_err(io_error(parent.display()))?;
        Ok(self.path(diff_id))
    }

    /// Removes every unpacked layer whose diff_id is not in `keep` and whose
    /// lowerdir is not in `in_use`. `done` goes first, so that a layer cut
    /// short by a crash is unpacked again rather than used.
    pub fn retain(
        &self,
        keep: &HashSet<Digest>,
        in_use: &HashSet<PathBuf>,
    ) -> Result<Removed, LayerError> {
        let mut removed = Removed::default();
        for algorithm in [Algorithm::Sha256, Algorithm::Sha512] {
            let dir = self.root.join(algorithm.name());
            let entries = fs::read_dir(&dir).map_err(io_error(dir.display()))?;
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                let Ok(diff_id) = Digest::parse(&format!("{}:{name}", algorithm.name())) else {
                    continue;
                };
                if keep.contains(&diff_id) || in_use.contains(&self.path(&diff_id)) {
                    continue;
                }
                let layer = entry.path();
                match fs::remove_file(layer.join(DONE)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_error(layer.display())(e)),
                }
                // Never follows links: a layer's symlinks stay inside it.
                match fs::remove_dir_all(&layer) {
                    Ok(()) => removed.add(0),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_error(layer.display())(e)),
                }
            }
        }
        Ok(removed)
    }

    /// Unpacks every layer of a pulled image; its lowerdirs, bottom first.
    pub fn unpack_image(
        &self,
        store: &Store,
        record: &ImageRecord,
    ) -> Result<Vec<PathBuf>, LayerError> {
        let bytes = read_blob(store, &record.manifest, limits::MAX_MANIFEST as u64)?;
        let Parsed::Manifest(manifest) = parse_manifest(&bytes, None)? else {
            return Err(LayerError::NotAnImage(record.manifest.clone()));
        };
        let bytes = read_blob(store, &record.config, limits::MAX_CONFIG as u64)?;
        let diff_ids = parse_config(&bytes)?.rootfs.diff_ids;
        if diff_ids.len() != manifest.layers.len() {
            return Err(LayerError::Count {
                layers: manifest.layers.len(),
                diff_ids: diff_ids.len(),
            });
        }
        manifest
            .layers
            .iter()
            .zip(&diff_ids)
            .map(|(layer, diff_id)| self.unpack(store, layer, diff_id))
            .collect()
    }
}
