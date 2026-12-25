//! The public images of the `apps` boot of `cargo xtask test vm` (WBS 2.14,
//! #87): pinned by digest, fetched once from Docker Hub into the cache of the
//! runner, then only read from there and served by [`crate::test_registry`].
//! The VM itself never reaches the internet.
//!
//! The cache is a nok-image content store (`blobs/sha256/<hex>`, the blob
//! layout of an OCI image layout, and `refs/`). Every use hashes every blob
//! again; a blob that does not match is removed and fetched once more, and
//! a second mismatch fails the test.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use nok_image::digest::{Algorithm, Digest, Hasher};
use nok_image::manifest::{Parsed, parse_manifest};
use nok_image::platform::Wanted;
use nok_image::reference::Reference;
use nok_image::registry::client::Client;
use nok_image::registry::config::RegistryConfig;
use nok_image::registry::http::{CA_BUNDLE, load_roots};
use nok_image::store::{ImageRecord, Store};

/// One public image, by the digest of its index or manifest (what `docker pull
/// name@sha256:…` takes). The tag is only a note of where it came from.
#[derive(Debug)]
pub struct Pinned {
    /// Path below the upstream registry; the VM asks the mirror for this path.
    pub repository: &'static str,
    pub tag: &'static str,
    pub index: &'static str,
}

pub const NGINX: Pinned = Pinned {
    repository: "library/nginx",
    tag: "1.30-alpine",
    index: "sha256:83cc137be6094da4a311e2882a048eb15d463ff06250f4c05dd611d27468bdce",
};
pub const REDIS: Pinned = Pinned {
    repository: "library/redis",
    tag: "8-alpine",
    index: "sha256:7c001f908c1ff6b7cb87fabf75dce17abea4de0f4a4a1e26d94a43a7c2a4ddb2",
};
pub const POSTGRES: Pinned = Pinned {
    repository: "library/postgres",
    tag: "18-alpine",
    index: "sha256:5a7b763f3942d5a6fb42d1d966db8b86de69dfb6ebe7a95670231bc110622a9d",
};
pub const IMAGES: [&Pinned; 3] = [&NGINX, &REDIS, &POSTGRES];

/// The VM runs on x86_64.
const ARCHITECTURE: &str = "amd64";

/// A verified blob in the cache.
#[derive(Debug, Clone)]
pub struct CachedBlob {
    pub digest: String,
    /// Of the index and the manifest; empty for the others.
    pub media_type: String,
    pub path: PathBuf,
    pub size: u64,
}

/// The blobs of `image` for amd64: index, manifest, config, then layers.
#[derive(Debug)]
pub struct CachedImage {
    pub pinned: &'static Pinned,
    pub blobs: Vec<CachedBlob>,
}

/// Every pinned image, verified, fetching what is missing or wrong.
pub fn prepare(dir: &Path) -> Result<Vec<CachedImage>> {
    prepare_pinned(dir, "docker.io", &IMAGES)
}

/// Fetch and verify images of an additional upstream registry.
pub fn prepare_pinned(
    dir: &Path,
    registry: &str,
    images: &[&'static Pinned],
) -> Result<Vec<CachedImage>> {
    let store = Arc::new(Store::open(dir).with_context(|| format!("open {}", dir.display()))?);
    images
        .iter()
        .map(|&pinned| {
            let reference = reference(registry, pinned)?;
            let found = match store.get_ref(&reference)? {
                Some(record) => verify(&store, pinned, &record)?,
                None => Err(Vec::new()),
            };
            let blobs = match found {
                Ok(blobs) => blobs,
                Err(bad) => {
                    for digest in &bad {
                        println!("test images: {digest} is missing or wrong, fetching it");
                        let _ = fs::remove_file(store.blob_path(digest));
                    }
                    let record = fetch(&store, &reference)?;
                    match verify(&store, pinned, &record)? {
                        Ok(blobs) => blobs,
                        Err(bad) => bail!("{}: blobs still do not match: {bad:?}", pinned.tag),
                    }
                }
            };
            let size: u64 = blobs.iter().map(|b| b.size).sum();
            println!(
                "test images: {}:{} ({} blobs, {} MB) verified",
                pinned.repository,
                pinned.tag,
                blobs.len(),
                size >> 20
            );
            Ok(CachedImage { pinned, blobs })
        })
        .collect()
}

fn reference(registry: &str, pinned: &Pinned) -> Result<Reference> {
    let text = format!("{registry}/{}@{}", pinned.repository, pinned.index);
    Reference::parse(&text).with_context(|| format!("reference {text}"))
}

/// The blobs of `record`, or the digests of the blobs that are missing or do
/// not hash to their name.
fn verify(
    store: &Store,
    pinned: &Pinned,
    record: &ImageRecord,
) -> Result<std::result::Result<Vec<CachedBlob>, Vec<Digest>>> {
    if record.top.to_string() != pinned.index {
        bail!("{}: the cache names {} for it", pinned.tag, record.top);
    }
    let mut blobs = Vec::new();
    let mut bad = Vec::new();
    let mut check = |digest: &Digest, media_type: &str| -> Result<Option<Vec<u8>>> {
        let path = store.blob_path(digest);
        if !path.is_file() || hash(&path)? != *digest {
            bad.push(digest.clone());
            return Ok(None);
        }
        let size = fs::metadata(&path)?.len();
        // Only the index and the manifest are read again.
        let bytes = (!media_type.is_empty())
            .then(|| fs::read(&path))
            .transpose()?;
        blobs.push(CachedBlob {
            digest: digest.to_string(),
            media_type: media_type.to_owned(),
            path,
            size,
        });
        Ok(bytes)
    };
    let Some(index) = check(&record.top, &record.top_media_type)? else {
        return Ok(Err(bad));
    };
    let manifest = match parse_manifest(&index, Some(&record.top_media_type))? {
        Parsed::Manifest(manifest) => manifest,
        Parsed::Index(index) => {
            let chosen = nok_image::platform::select(
                &index,
                &Wanted {
                    architecture: ARCHITECTURE.to_owned(),
                },
            )?;
            if chosen.digest != record.manifest {
                bail!(
                    "{}: cached manifest does not match the amd64 descriptor",
                    pinned.tag
                );
            }
            let Some(manifest) = check(&chosen.digest, &chosen.media_type)? else {
                return Ok(Err(bad));
            };
            let Parsed::Manifest(manifest) = parse_manifest(&manifest, Some(&chosen.media_type))?
            else {
                bail!("{}: {} is not a manifest", pinned.tag, chosen.digest);
            };
            manifest
        }
    };
    for blob in std::iter::once(&manifest.config).chain(&manifest.layers) {
        check(&blob.digest, "")?;
    }
    Ok(if bad.is_empty() { Ok(blobs) } else { Err(bad) })
}

fn hash(path: &Path) -> Result<Digest> {
    let mut file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Hasher::new(Algorithm::Sha256);
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hasher.finish());
        }
        hasher.update(&buf[..n]);
    }
}

/// Pulls `reference` anonymously into `store`.
fn fetch(store: &Arc<Store>, reference: &Reference) -> Result<ImageRecord> {
    println!("test images: fetching {reference} from its pinned registry");
    let bundle = std::env::var_os("SSL_CERT_FILE").map_or_else(|| CA_BUNDLE.into(), PathBuf::from);
    let roots = load_roots(&bundle, &[])?;
    let client = Arc::new(Client::new(RegistryConfig::default(), roots)?);
    let wanted = Wanted {
        architecture: ARCHITECTURE.to_owned(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let record = runtime.block_on(client.pull(reference, store, &wanted, None))?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_images_are_index_digests_under_docker_hub() {
        for pinned in IMAGES {
            let reference = reference("docker.io", pinned).unwrap();
            assert_eq!(reference.registry(), "docker.io");
            assert_eq!(reference.digest().unwrap().to_string(), pinned.index);
            assert!(pinned.tag.ends_with("-alpine"), "the small variant");
        }
    }

    #[test]
    fn a_blob_that_does_not_match_is_reported_and_others_pass() {
        let dir = crate::util::target_dir().join("xtask/test-images-unit");
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        let index = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[]}"#;
        let digest = Digest::of(Algorithm::Sha256, index);
        store.put(&digest, index).unwrap();
        let pinned = Pinned {
            repository: "library/x",
            tag: "1",
            index: Box::leak(digest.to_string().into_boxed_str()),
        };
        let record = ImageRecord {
            reference: String::new(),
            top: digest.clone(),
            top_media_type: "application/vnd.oci.image.index.v1+json".to_owned(),
            manifest: digest.clone(),
            config: digest.clone(),
        };
        // The index does not list the manifest.
        assert!(verify(&store, &pinned, &record).is_err());
        // A changed blob is reported, not trusted.
        fs::write(store.blob_path(&digest), b"changed").unwrap();
        let bad = verify(&store, &pinned, &record).unwrap().unwrap_err();
        assert_eq!(bad, vec![digest]);
    }
}
