//! Manifests and indexes as a registry sends them. The first byte picks the
//! `Content-Type` the registry claims. Whatever parses keeps the limits.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_fuzz::choice;
use nok_image::limits::{MAX_INDEX, MAX_LAYERS, MAX_SIZE};
use nok_image::manifest::{Parsed, media, parse_manifest};

const CLAIMED: &[Option<&str>] = &[
    None,
    Some(media::OCI_MANIFEST),
    Some(media::OCI_INDEX),
    Some(media::DOCKER_MANIFEST),
    Some(media::DOCKER_LIST),
    Some(media::SCHEMA1_SIGNED),
    Some("application/vnd.oci.image.manifest.v1+json; charset=utf-8"),
    Some("text/plain"),
];

fuzz_target!(|data: &[u8]| {
    let (pick, bytes) = choice(data);
    let claimed = CLAIMED[usize::from(pick) % CLAIMED.len()];
    match parse_manifest(bytes, claimed) {
        Ok(Parsed::Manifest(manifest)) => {
            assert!(manifest.layers.len() <= MAX_LAYERS);
            assert!(manifest.config.size <= MAX_SIZE);
            assert!(manifest.layers.iter().all(|l| l.size <= MAX_SIZE));
        }
        Ok(Parsed::Index(index)) => {
            assert!(index.manifests.len() <= MAX_INDEX);
            assert!(index.manifests.iter().all(|m| m.size <= MAX_SIZE));
        }
        Err(_) => {}
    }
});
