//! Image manifests and indexes: OCI and Docker v2 schema2 (#66).
//!
//! Unknown fields are ignored: images come from anyone and the specs allow
//! extensions, and only the fields read here are used. Unknown media types of
//! a manifest, its config or a layer are refused; unknown index entries are
//! left for [`crate::platform`] to skip. Docker schema1 is refused.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::digest::Digest;
use crate::limits::{self, LimitError};

pub mod media {
    pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
    pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
    pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
    pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
    pub const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
    pub const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
    pub const OCI_LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
    pub const OCI_LAYER_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
    pub const OCI_LAYER_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";
    pub const DOCKER_LAYER: &str = "application/vnd.docker.image.rootfs.diff.tar";
    pub const DOCKER_LAYER_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
    pub const SCHEMA1: &str = "application/vnd.docker.distribution.manifest.v1+json";
    pub const SCHEMA1_SIGNED: &str = "application/vnd.docker.distribution.manifest.v1+prettyjws";
}

/// How a layer blob is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Zstd,
}

/// The compression of a layer media type, or `None` if it is not a layer
/// NokOS can unpack (foreign and non-distributable layers included).
pub fn layer_compression(media_type: &str) -> Option<Compression> {
    match media_type {
        media::OCI_LAYER | media::DOCKER_LAYER => Some(Compression::None),
        media::OCI_LAYER_GZIP | media::DOCKER_LAYER_GZIP => Some(Compression::Gzip),
        media::OCI_LAYER_ZSTD => Some(Compression::Zstd),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Platform {
    pub architecture: String,
    pub os: String,
    #[serde(default)]
    pub variant: Option<String>,
}

/// A pointer to a blob.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: Digest,
    pub size: u64,
    #[serde(default)]
    pub platform: Option<Platform>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

/// An image: one config and its layers, bottom first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageManifest {
    pub media_type: String,
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}

/// A list of manifests, usually one per platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageIndex {
    pub media_type: String,
    pub manifests: Vec<Descriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Manifest(ImageManifest),
    Index(ImageIndex),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error(transparent)]
    Limit(#[from] LimitError),
    #[error("not a manifest: {0}")]
    Json(String),
    #[error("schemaVersion {0} is not supported (2)")]
    SchemaVersion(u32),
    #[error("Docker schema1 manifests are not supported; push the image again with a current tool")]
    Schema1,
    #[error("media type {0:?} is not a manifest or index NokOS reads")]
    MediaType(String),
    #[error("media type {given:?} does not match {inside:?} in the manifest")]
    MediaTypeMismatch { given: String, inside: String },
    #[error("{0}")]
    Shape(&'static str),
    #[error("config media type {0:?} is not supported")]
    ConfigType(String),
    #[error("layer media type {0:?} is not supported")]
    LayerType(String),
    #[error("{what} claims {size} bytes, more than {max}")]
    TooBig {
        what: &'static str,
        size: u64,
        max: u64,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Raw {
    schema_version: u32,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    config: Option<Descriptor>,
    #[serde(default)]
    layers: Option<Vec<Descriptor>>,
    #[serde(default)]
    manifests: Option<Vec<Descriptor>>,
}

/// Parses a manifest or an index. `media_type` is what the registry said
/// (`Content-Type`, parameters allowed); without it the document decides.
pub fn parse_manifest(bytes: &[u8], media_type: Option<&str>) -> Result<Parsed, ManifestError> {
    limits::check_size("manifest", bytes, limits::MAX_MANIFEST)?;
    limits::check_depth(bytes)?;
    let given = media_type.map(|m| m.split(';').next().unwrap_or(m).trim().to_owned());
    if matches!(
        given.as_deref(),
        Some(media::SCHEMA1 | media::SCHEMA1_SIGNED)
    ) {
        return Err(ManifestError::Schema1);
    }
    let raw: Raw = serde_json::from_slice(bytes).map_err(|e| ManifestError::Json(e.to_string()))?;
    if raw.schema_version == 1 {
        return Err(ManifestError::Schema1);
    }
    if raw.schema_version != 2 {
        return Err(ManifestError::SchemaVersion(raw.schema_version));
    }
    let media_type = match (given, raw.media_type) {
        (Some(given), Some(inside)) if given != inside => {
            return Err(ManifestError::MediaTypeMismatch { given, inside });
        }
        (Some(given), _) => given,
        (None, Some(inside)) => inside,
        // OCI allows leaving it out; the fields tell which it is.
        (None, None) if raw.manifests.is_some() => media::OCI_INDEX.to_owned(),
        (None, None) => media::OCI_MANIFEST.to_owned(),
    };
    match media_type.as_str() {
        media::OCI_MANIFEST | media::DOCKER_MANIFEST => {
            if raw.manifests.is_some() {
                return Err(ManifestError::Shape("a manifest has no manifests list"));
            }
            let config = raw
                .config
                .ok_or(ManifestError::Shape("the manifest has no config"))?;
            let layers = raw
                .layers
                .ok_or(ManifestError::Shape("the manifest has no layers"))?;
            check_manifest(&config, &layers)?;
            Ok(Parsed::Manifest(ImageManifest {
                media_type,
                config,
                layers,
            }))
        }
        media::OCI_INDEX | media::DOCKER_LIST => {
            if raw.config.is_some() || raw.layers.is_some() {
                return Err(ManifestError::Shape("an index has no config or layers"));
            }
            let manifests = raw
                .manifests
                .ok_or(ManifestError::Shape("the index has no manifests"))?;
            limits::check_count("index", manifests.len(), limits::MAX_INDEX)?;
            for m in &manifests {
                check_size("index entry", m.size, limits::MAX_MANIFEST as u64)?;
            }
            Ok(Parsed::Index(ImageIndex {
                media_type,
                manifests,
            }))
        }
        media::SCHEMA1 | media::SCHEMA1_SIGNED => Err(ManifestError::Schema1),
        other => Err(ManifestError::MediaType(other.to_owned())),
    }
}

fn check_manifest(config: &Descriptor, layers: &[Descriptor]) -> Result<(), ManifestError> {
    if !matches!(
        config.media_type.as_str(),
        media::OCI_CONFIG | media::DOCKER_CONFIG
    ) {
        return Err(ManifestError::ConfigType(config.media_type.clone()));
    }
    check_size("config", config.size, limits::MAX_CONFIG as u64)?;
    limits::check_count("layers", layers.len(), limits::MAX_LAYERS)?;
    for layer in layers {
        if layer_compression(&layer.media_type).is_none() {
            return Err(ManifestError::LayerType(layer.media_type.clone()));
        }
        check_size("layer", layer.size, limits::MAX_LAYER)?;
    }
    Ok(())
}

fn check_size(what: &'static str, size: u64, max: u64) -> Result<(), ManifestError> {
    let max = max.min(limits::MAX_SIZE);
    if size > max {
        return Err(ManifestError::TooBig { what, size, max });
    }
    Ok(())
}
