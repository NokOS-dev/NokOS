//! Choosing the manifest for this node from an index (#66).
//!
//! Only linux images of the node's architecture. arm64 takes no variant or
//! `v8`; amd64 prefers no variant, then `v1`. Attestation manifests
//! (`unknown/unknown`, `vnd.docker.reference.type`) and entries that are not
//! image manifests are skipped.

use crate::manifest::{Descriptor, ImageIndex, media};

/// What the node runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub architecture: String,
}

impl Wanted {
    /// The architecture this program was built for, in OCI names.
    pub fn host() -> Self {
        let architecture = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        };
        Self {
            architecture: architecture.to_owned(),
        }
    }

    /// How well `variant` fits: lower is better, `None` does not fit.
    fn rank(&self, variant: Option<&str>) -> Option<u8> {
        match (self.architecture.as_str(), variant) {
            (_, None) => Some(0),
            ("arm64", Some("v8")) => Some(0),
            ("amd64", Some("v1")) => Some(1),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("no linux/{wanted} image in the index; it has: {available}")]
pub struct NoMatch {
    pub wanted: String,
    pub available: String,
}

/// The best manifest for `wanted`.
pub fn select<'a>(index: &'a ImageIndex, wanted: &Wanted) -> Result<&'a Descriptor, NoMatch> {
    let is_image = |d: &Descriptor| {
        matches!(
            d.media_type.as_str(),
            media::OCI_MANIFEST | media::DOCKER_MANIFEST
        )
    };
    let is_attestation = |d: &Descriptor| {
        d.annotations.contains_key("vnd.docker.reference.type")
            || d.platform.as_ref().is_some_and(|p| p.os == "unknown")
    };
    index
        .manifests
        .iter()
        .filter(|d| is_image(d) && !is_attestation(d))
        .filter_map(|d| {
            let p = d.platform.as_ref()?;
            if p.os != "linux" || p.architecture != wanted.architecture {
                return None;
            }
            Some((wanted.rank(p.variant.as_deref())?, d))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, d)| d)
        .ok_or_else(|| NoMatch {
            wanted: wanted.architecture.clone(),
            available: index
                .manifests
                .iter()
                .filter_map(|d| d.platform.as_ref())
                .map(|p| match &p.variant {
                    Some(v) => format!("{}/{}/{v}", p.os, p.architecture),
                    None => format!("{}/{}", p.os, p.architecture),
                })
                .collect::<Vec<_>>()
                .join(", "),
        })
}
