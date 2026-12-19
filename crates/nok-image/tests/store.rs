//! The content store in a temporary directory.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use nok_image::digest::{Algorithm, Digest};
use nok_image::reference::Reference;
use nok_image::store::{ImageRecord, LAYOUT_VERSION, Store, StoreError, read_blob};

/// A new empty directory for one test, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("nok-image-{}-{name}", std::process::id()));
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

fn sha256(bytes: &[u8]) -> Digest {
    Digest::of(Algorithm::Sha256, bytes)
}

fn ingest_is_empty(store: &Store) -> bool {
    fs::read_dir(store.root().join("ingest"))
        .unwrap()
        .next()
        .is_none()
}

#[test]
fn a_good_blob_is_stored_and_read_back() {
    let dir = TempDir::new("good");
    let store = Store::open(&dir.0).unwrap();
    assert_eq!(
        fs::read_to_string(dir.0.join("layout")).unwrap(),
        LAYOUT_VERSION
    );
    let data = b"hello layer";
    let digest = sha256(data);
    store.put(&digest, data).unwrap();
    assert!(store.contains(&digest));
    assert_eq!(read_blob(&store, &digest, 100).unwrap(), data);
    // Storing it again, as a second download would, is fine.
    store.put(&digest, data).unwrap();
    let sha512 = Digest::of(Algorithm::Sha512, data);
    store.put(&sha512, data).unwrap();
    assert!(
        store
            .blob_path(&sha512)
            .starts_with(dir.0.join("blobs/sha512"))
    );
    assert!(ingest_is_empty(&store));
}

#[test]
fn wrong_content_never_gets_a_name() {
    let dir = TempDir::new("wrong");
    let store = Store::open(&dir.0).unwrap();
    let expected = sha256(b"what the manifest said");
    let err = store
        .put(&expected, b"what the registry sent!")
        .unwrap_err();
    assert!(matches!(err, StoreError::Mismatch { .. }), "{err}");
    assert!(!store.contains(&expected));
    assert!(ingest_is_empty(&store));
}

#[test]
fn short_and_long_blobs_are_refused() {
    let dir = TempDir::new("sizes");
    let store = Store::open(&dir.0).unwrap();
    let data = b"0123456789";
    let digest = sha256(data);

    // Cut off: the connection ended early.
    let mut short = store.ingest(&digest, 10).unwrap();
    short.write_all(&data[..5]).unwrap();
    let err = short.commit().unwrap_err();
    assert!(matches!(err, StoreError::Size { got: 5, .. }), "{err}");

    // More than announced: refused at the write, before the disk fills.
    let mut long = store.ingest(&digest, 4).unwrap();
    assert!(long.write_all(data).is_err());
    drop(long);

    assert!(!store.contains(&digest));
    assert!(ingest_is_empty(&store));
}

#[test]
fn opening_clears_leftovers_and_checks_the_layout() {
    let dir = TempDir::new("open");
    let store = Store::open(&dir.0).unwrap();
    let leftover = dir.0.join("ingest/abc-1-0");
    fs::write(&leftover, b"half a layer").unwrap();
    // An unfinished download that is never committed nor dropped.
    let unfinished = store.ingest(&sha256(b"x"), 1).unwrap();
    std::mem::forget(unfinished);
    drop(store);
    let store = Store::open(&dir.0).unwrap();
    assert!(ingest_is_empty(&store));

    fs::write(dir.0.join("layout"), "2").unwrap();
    assert!(matches!(Store::open(&dir.0), Err(StoreError::Layout(v)) if v == "2"));
}

#[test]
fn a_changed_blob_is_noticed_when_read() {
    let dir = TempDir::new("tamper");
    let store = Store::open(&dir.0).unwrap();
    let data = b"config";
    let digest = sha256(data);
    store.put(&digest, data).unwrap();
    assert!(matches!(
        read_blob(&store, &digest, 3),
        Err(StoreError::Size { .. })
    ));
    fs::write(store.blob_path(&digest), b"CONFIG").unwrap();
    assert!(matches!(
        read_blob(&store, &digest, 100),
        Err(StoreError::Mismatch { .. })
    ));
}

#[test]
fn names_point_at_digests() {
    let dir = TempDir::new("refs");
    let store = Store::open(&dir.0).unwrap();
    let nginx = Reference::parse("nginx").unwrap();
    let record = |n: u8| ImageRecord {
        reference: String::new(),
        top: sha256(&[n]),
        top_media_type: "application/vnd.oci.image.index.v1+json".to_owned(),
        manifest: sha256(&[n, 1]),
        config: sha256(&[n, 2]),
    };
    assert_eq!(store.get_ref(&nginx).unwrap(), None);
    store.set_ref(&nginx, record(1)).unwrap();
    let got = store.get_ref(&nginx).unwrap().unwrap();
    assert_eq!(got.reference, "docker.io/library/nginx:latest");
    assert_eq!(got.top, sha256(&[1]));
    // The same image under its full name; then replaced.
    let full = Reference::parse("docker.io/library/nginx:latest").unwrap();
    store.set_ref(&full, record(2)).unwrap();
    assert_eq!(store.get_ref(&nginx).unwrap().unwrap().top, sha256(&[2]));

    let redis = Reference::parse("redis:7").unwrap();
    store.set_ref(&redis, record(3)).unwrap();
    let mut names: Vec<String> = store
        .refs()
        .unwrap()
        .into_iter()
        .map(|r| r.reference)
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "docker.io/library/nginx:latest",
            "docker.io/library/redis:7"
        ]
    );

    assert!(store.remove_ref(&nginx).unwrap());
    assert!(!store.remove_ref(&nginx).unwrap());
    assert_eq!(store.refs().unwrap().len(), 1);
}

#[test]
fn retain_blobs_removes_only_the_others() {
    let dir = TempDir::new("retain");
    let store = Store::open(&dir.0).unwrap();
    let kept = sha256(b"kept");
    let gone = sha256(b"gone, 10b");
    let gone512 = Digest::of(Algorithm::Sha512, b"gone too");
    store.put(&kept, b"kept").unwrap();
    store.put(&gone, b"gone, 10b").unwrap();
    store.put(&gone512, b"gone too").unwrap();
    let stray = dir.0.join("blobs/sha256/not-a-digest");
    fs::write(&stray, b"x").unwrap();

    let keep = std::collections::HashSet::from([kept.clone()]);
    let removed = store.retain_blobs(&keep).unwrap();
    assert_eq!((removed.count, removed.bytes), (2, 17));
    assert!(store.contains(&kept));
    assert!(!store.contains(&gone));
    assert!(!store.contains(&gone512));
    assert!(stray.exists());
    assert_eq!(store.retain_blobs(&keep).unwrap().count, 0);
}
