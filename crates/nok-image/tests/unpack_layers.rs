//! Unpacked layers next to the store: compression, diff_id, sharing and
//! crash leftovers. Linux only, as a user.

#![cfg(target_os = "linux")]

mod tarball;

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use nok_image::digest::{Algorithm, Digest};
use nok_image::manifest::Descriptor;
use nok_image::store::{ImageRecord, Store};
use nok_image::unpack::apply::Options;
use nok_image::unpack::layers::{LayerError, Layers};
use tarball::Tar;

const GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";
const TAR: &str = "application/vnd.oci.image.layer.v1.tar";

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("nok-layers-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha(bytes: &[u8]) -> Digest {
    Digest::of(Algorithm::Sha256, bytes)
}

fn compress(media_type: &str, tar: &[u8]) -> Vec<u8> {
    match media_type {
        GZIP => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(tar).unwrap();
            e.finish().unwrap()
        }
        ZSTD => ruzstd::encoding::compress_to_vec(tar, ruzstd::encoding::CompressionLevel::Fastest),
        _ => tar.to_vec(),
    }
}

/// Puts the layer blob in the store; its descriptor and diff_id.
fn put_layer(store: &Store, media_type: &str, tar: &[u8]) -> (Descriptor, Digest) {
    let blob = compress(media_type, tar);
    let digest = sha(&blob);
    store.put(&digest, &blob).unwrap();
    let descriptor = Descriptor {
        media_type: media_type.to_owned(),
        digest,
        size: blob.len() as u64,
        platform: None,
        annotations: Default::default(),
    };
    (descriptor, sha(tar))
}

fn setup(name: &str) -> (TempDir, Store, Layers) {
    let dir = TempDir::new(name);
    let store = Store::open(dir.0.join("images")).unwrap();
    let layers = Layers::open(&store, Options { owners: false }).unwrap();
    (dir, store, layers)
}

#[test]
fn every_compression_unpacks_to_the_same_layer() {
    let (_dir, store, layers) = setup("compression");
    let tar = Tar::new().file("etc/motd", b"hi\n").finish();
    let mut paths = Vec::new();
    for media_type in [TAR, GZIP, ZSTD] {
        let (layer, diff_id) = put_layer(&store, media_type, &tar);
        let path = layers.unpack(&store, &layer, &diff_id).unwrap();
        assert_eq!(fs::read(path.join("etc/motd")).unwrap(), b"hi\n");
        assert!(layers.contains(&diff_id));
        paths.push(path);
    }
    // One directory for one diff_id, whatever the compression.
    assert!(paths.windows(2).all(|w| w[0] == w[1]));
    let done = fs::read_to_string(paths[0].parent().unwrap().join("done")).unwrap();
    assert_eq!(done, sha(&tar).to_string());
    let tmp = store.root().join("layers/tmp");
    assert_eq!(fs::read_dir(tmp).unwrap().count(), 0);
}

#[test]
fn retain_keeps_named_and_used_layers() {
    let (_dir, store, layers) = setup("retain");
    let mut unpacked = Vec::new();
    for name in ["named", "used", "unused"] {
        let tar = Tar::new().file(name, b"1").finish();
        let (layer, diff_id) = put_layer(&store, TAR, &tar);
        layers.unpack(&store, &layer, &diff_id).unwrap();
        unpacked.push(diff_id);
    }
    let keep = std::collections::HashSet::from([unpacked[0].clone()]);
    let in_use = std::collections::HashSet::from([layers.path(&unpacked[1])]);
    let removed = layers.retain(&keep, &in_use).unwrap();
    assert_eq!(removed.count, 1);
    assert!(layers.contains(&unpacked[0]));
    assert!(layers.contains(&unpacked[1]));
    assert!(!layers.contains(&unpacked[2]));
    assert!(!layers.path(&unpacked[2]).exists());
}

#[test]
fn a_wrong_diff_id_leaves_nothing() {
    let (_dir, store, layers) = setup("diff-id");
    let tar = Tar::new().file("a", b"1").finish();
    let (layer, _) = put_layer(&store, GZIP, &tar);
    let claimed = sha(b"another layer");
    let err = layers.unpack(&store, &layer, &claimed).unwrap_err();
    assert!(matches!(err, LayerError::DiffId { .. }), "{err}");
    assert!(!layers.contains(&claimed));
    assert!(!layers.path(&claimed).exists());
    assert_eq!(
        fs::read_dir(store.root().join("layers/tmp"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn a_hostile_layer_leaves_nothing() {
    let (_dir, store, layers) = setup("hostile");
    let tar = Tar::new().file("ok", b"1").file("../escape", b"2").finish();
    let (layer, diff_id) = put_layer(&store, GZIP, &tar);
    let err = layers.unpack(&store, &layer, &diff_id).unwrap_err();
    assert!(matches!(err, LayerError::Unpack { .. }), "{err}");
    assert!(!layers.contains(&diff_id));
    assert_eq!(
        fs::read_dir(store.root().join("layers/tmp"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn a_leftover_without_done_is_unpacked_again() {
    let (_dir, store, layers) = setup("leftover");
    let tar = Tar::new().file("whole", b"yes").finish();
    let (layer, diff_id) = put_layer(&store, TAR, &tar);
    // As if a crash came between the rename and `done`.
    let half = layers.path(&diff_id);
    fs::create_dir_all(&half).unwrap();
    fs::write(half.join("half"), b"").unwrap();
    assert!(!layers.contains(&diff_id));
    let path = layers.unpack(&store, &layer, &diff_id).unwrap();
    assert!(path.join("whole").exists());
    assert!(!path.join("half").exists());

    // Unpacked already: nothing is read again, even with the blob gone.
    fs::remove_file(store.blob_path(&layer.digest)).unwrap();
    assert_eq!(layers.unpack(&store, &layer, &diff_id).unwrap(), path);
}

#[test]
fn an_image_gives_its_lowerdirs_bottom_first() {
    let (_dir, store, layers) = setup("image");
    let bottom = Tar::new().file("etc/os", b"bottom").finish();
    let top = Tar::new().file("etc/os", b"top").finish();
    let (l1, d1) = put_layer(&store, GZIP, &bottom);
    let (l2, d2) = put_layer(&store, ZSTD, &top);
    let config = format!(
        r#"{{"architecture":"amd64","os":"linux","rootfs":{{"type":"layers","diff_ids":["{d1}","{d2}"]}}}}"#
    );
    let layer = |l: &Descriptor| {
        format!(
            r#"{{"mediaType":"{}","digest":"{}","size":{}}}"#,
            l.media_type, l.digest, l.size
        )
    };
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{},{}]}}"#,
        sha(config.as_bytes()),
        config.len(),
        layer(&l1),
        layer(&l2)
    );
    store
        .put(&sha(config.as_bytes()), config.as_bytes())
        .unwrap();
    store
        .put(&sha(manifest.as_bytes()), manifest.as_bytes())
        .unwrap();
    let record = ImageRecord {
        reference: "example.test/app:1".to_owned(),
        top: sha(manifest.as_bytes()),
        top_media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
        manifest: sha(manifest.as_bytes()),
        config: sha(config.as_bytes()),
    };
    let lowers = layers.unpack_image(&store, &record).unwrap();
    assert_eq!(lowers, [layers.path(&d1), layers.path(&d2)]);
    assert_eq!(fs::read(lowers[1].join("etc/os")).unwrap(), b"top");
}
