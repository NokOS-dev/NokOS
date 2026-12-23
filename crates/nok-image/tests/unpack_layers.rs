//! Unpacked layers next to the store: compression, diff_id, sharing and
//! crash leftovers. Linux only, as a user.

#![cfg(target_os = "linux")]

mod tarball;

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use nok_image::digest::{Algorithm, Digest};
use nok_image::gc;
use nok_image::manifest::Descriptor;
use nok_image::reference::Reference;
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
    // A crash between the rename and `done` in an older writer.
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
fn concurrent_pulls_publish_one_complete_layer() {
    let (_dir, store, layers) = setup("concurrent");
    let tar = Tar::new().file("whole", b"yes").finish();
    let (layer, diff_id) = put_layer(&store, GZIP, &tar);
    let half = layers.path(&diff_id);
    fs::create_dir_all(&half).unwrap();
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let opened = Layers::open(&store, Options { owners: false }).unwrap();
                barrier.wait();
                let path = opened.unpack(&store, &layer, &diff_id).unwrap();
                assert_eq!(fs::read(path.join("whole")).unwrap(), b"yes");
            });
        }
    });
    assert!(layers.contains(&diff_id));
    assert_eq!(
        fs::read_dir(store.root().join("layers/tmp"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn an_image_gives_its_lowerdirs_bottom_first() {
    let (_dir, store, layers) = setup("image");
    let bottom = Tar::new().file("etc/os", b"bottom").finish();
    let top = Tar::new().file("etc/os", b"top").finish();
    let l1 = put_layer(&store, GZIP, &bottom);
    let l2 = put_layer(&store, ZSTD, &top);
    let (d1, d2) = (l1.1.clone(), l2.1.clone());
    let record = put_image(&store, &[l1, l2]);
    let lowers = layers.unpack_image(&store, &record).unwrap();
    assert_eq!(lowers, [layers.path(&d1), layers.path(&d2)]);
    assert_eq!(fs::read(lowers[1].join("etc/os")).unwrap(), b"top");
}

/// Stores the config and manifest of an image of `layers`; its record.
fn put_image(store: &Store, layers: &[(Descriptor, Digest)]) -> ImageRecord {
    let diff_ids: Vec<String> = layers.iter().map(|(_, d)| format!("\"{d}\"")).collect();
    let config = format!(
        r#"{{"architecture":"amd64","os":"linux","rootfs":{{"type":"layers","diff_ids":[{}]}}}}"#,
        diff_ids.join(",")
    );
    let descriptors: Vec<String> = layers
        .iter()
        .map(|(l, _)| {
            format!(
                r#"{{"mediaType":"{}","digest":"{}","size":{}}}"#,
                l.media_type, l.digest, l.size
            )
        })
        .collect();
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{}]}}"#,
        sha(config.as_bytes()),
        config.len(),
        descriptors.join(",")
    );
    store
        .put(&sha(config.as_bytes()), config.as_bytes())
        .unwrap();
    store
        .put(&sha(manifest.as_bytes()), manifest.as_bytes())
        .unwrap();
    ImageRecord {
        reference: "example.test/app:1".to_owned(),
        top: sha(manifest.as_bytes()),
        top_media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
        manifest: sha(manifest.as_bytes()),
        config: sha(config.as_bytes()),
    }
}

#[test]
fn gc_removes_what_no_name_or_container_uses() {
    let (dir, store, layers) = setup("gc");
    let shared = put_layer(&store, TAR, &Tar::new().file("shared", b"1").finish());
    let own = put_layer(&store, TAR, &Tar::new().file("own", b"2").finish());
    let used = put_layer(&store, TAR, &Tar::new().file("used", b"3").finish());
    let kept = put_image(&store, std::slice::from_ref(&shared));
    let dropped = put_image(&store, &[shared.clone(), own.clone(), used.clone()]);
    let app = Reference::parse("example.test/app:1").unwrap();
    let old = Reference::parse("example.test/old:1").unwrap();
    store.set_ref(&app, kept.clone()).unwrap();
    store.set_ref(&old, dropped.clone()).unwrap();
    layers.unpack_image(&store, &dropped).unwrap();
    // A container still runs on the third layer.
    let containers = dir.0.join("containers");
    fs::create_dir_all(containers.join("c1")).unwrap();
    gc::write_lowers(&containers.join("c1"), &[layers.path(&used.1)]).unwrap();

    let nothing = gc::collect(&store, &layers, &containers).unwrap();
    assert_eq!((nothing.blobs.count, nothing.layers.count), (0, 0));

    store.remove_ref(&old).unwrap();
    let collected = gc::collect(&store, &layers, &containers).unwrap();
    // The old manifest, its config and two layer blobs; one layer directory.
    assert_eq!(collected.blobs.count, 4);
    assert_eq!(collected.layers.count, 1);
    for digest in [&kept.manifest, &kept.config, &shared.0.digest] {
        assert!(store.contains(digest), "{digest}");
    }
    assert!(!store.contains(&dropped.manifest));
    assert!(!store.contains(&own.0.digest));
    assert!(layers.contains(&shared.1));
    assert!(layers.contains(&used.1));
    assert!(!layers.contains(&own.1));

    // A container that does not say what it uses keeps every layer.
    fs::create_dir_all(containers.join("old")).unwrap();
    fs::remove_dir_all(containers.join("c1")).unwrap();
    let kept_all = gc::collect(&store, &layers, &containers).unwrap();
    assert!(kept_all.layers_kept);
    assert!(layers.contains(&used.1));
}
