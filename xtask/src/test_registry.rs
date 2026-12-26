//! A small read-only registry for `cargo xtask test vm` (WBS 2.13, #52
//! decision 6), on 127.0.0.1 only. The VM reaches it through the gateway of
//! the QEMU user network, as a mirror in its machine configuration. No public
//! registry is used.
//!
//! It serves [`REPOSITORY`]:[`TAG`]: one plain tar layer with the `vm-check`
//! example of nok-runtime as `/bin/check`, whose `payload` modes the test
//! runs (`sleep` by default). Besides it, the public images of
//! [`crate::test_images`] (WBS 2.14) under their Docker Hub paths, from the
//! cache.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::test_images::CachedImage;
use crate::util;

/// The registry name the VM uses; its mirror is this server.
pub const REGISTRY: &str = "test.local";
pub const REPOSITORY: &str = "nokos/check";
pub const TAG: &str = "1";
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";

/// Where a blob's bytes are.
enum Content {
    Bytes(Vec<u8>),
    /// A blob of the cache of [`crate::test_images`], streamed from its file.
    File(PathBuf),
}

/// One content-addressed blob.
struct Blob {
    digest: String,
    /// Sent as the `Content-Type`; empty for blobs that are not manifests.
    media_type: String,
    size: u64,
    content: Content,
}

impl Blob {
    fn new(work: &Path, media_type: &str, bytes: Vec<u8>) -> Result<Self> {
        let path = work.join("blob");
        fs::write(&path, &bytes)?;
        let digest = format!("sha256:{}", util::sha256(&path)?);
        Ok(Self {
            digest,
            media_type: media_type.to_owned(),
            size: bytes.len() as u64,
            content: Content::Bytes(bytes),
        })
    }

    /// A manifest or an index, asked for under `manifests/`.
    fn is_manifest(&self) -> bool {
        self.media_type.contains(".manifest.") || self.media_type.contains(".index.")
    }
}

/// One repository: its tags and every blob it serves.
struct Repository {
    name: String,
    tags: Vec<(String, String)>,
    blobs: Vec<Blob>,
}

/// A ustar header for `name`, then `data` and padding.
fn entry(tar: &mut Vec<u8>, name: &str, directory: bool, mode: u32, data: &[u8]) {
    let mut b = [0u8; 512];
    b[..name.len()].copy_from_slice(name.as_bytes());
    let octal = |b: &mut [u8], v: u64| {
        let text = format!("{v:0w$o}\0", w = b.len() - 1);
        b.copy_from_slice(text.as_bytes());
    };
    octal(&mut b[100..108], u64::from(mode));
    octal(&mut b[108..116], 0);
    octal(&mut b[116..124], 0);
    octal(&mut b[124..136], data.len() as u64);
    octal(&mut b[136..148], 1_700_000_000);
    b[156] = if directory { b'5' } else { b'0' };
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    b[148..156].fill(b' ');
    let sum: u32 = b.iter().map(|&x| u32::from(x)).sum();
    b[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    tar.extend_from_slice(&b);
    tar.extend_from_slice(data);
    tar.resize(tar.len().div_ceil(512) * 512, 0);
}

/// [`REPOSITORY`]: manifest first, then config and layer.
fn check_image(work: &Path, check: &[u8]) -> Result<Repository> {
    let mut tar = Vec::new();
    for dir in ["bin/", "tmp/", "etc/"] {
        entry(&mut tar, dir, true, 0o755, b"");
    }
    entry(&mut tar, "bin/check", false, 0o755, check);
    // The groups fixture gets 50000 from image membership and 1234 from CRI.
    entry(
        &mut tar,
        "etc/passwd",
        false,
        0o644,
        b"root:x:0:0:root:/tmp:/bin/check\ngroups-test:x:1000:1000:groups test:/tmp:/bin/check\n",
    );
    entry(
        &mut tar,
        "etc/group",
        false,
        0o644,
        b"root:x:0:\ngroups-primary:x:1000:\ngroups-image:x:50000:groups-test\n",
    );
    tar.extend_from_slice(&[0; 1024]);
    let layer = Blob::new(work, LAYER, tar)?;
    let config = format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"Env":["PATH=/bin"],"Cmd":["/bin/check","payload","sleep"],"WorkingDir":"/tmp"}},"rootfs":{{"type":"layers","diff_ids":["{}"]}}}}"#,
        layer.digest
    );
    let config = Blob::new(work, CONFIG, config.into_bytes())?;
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"{MANIFEST}","config":{{"mediaType":"{CONFIG}","digest":"{}","size":{}}},"layers":[{{"mediaType":"{LAYER}","digest":"{}","size":{}}}]}}"#,
        config.digest, config.size, layer.digest, layer.size
    );
    let manifest = Blob::new(work, MANIFEST, manifest.into_bytes())?;
    Ok(Repository {
        name: REPOSITORY.to_owned(),
        tags: vec![(TAG.to_owned(), manifest.digest.clone())],
        blobs: vec![manifest, config, layer],
    })
}

/// The same test image, served within a guest with no network device.
pub(crate) fn guest_files(work: &Path, check: &[u8]) -> Result<Vec<(String, u32, Vec<u8>)>> {
    let image = check_image(work, check)?;
    let mut files = Vec::new();
    for blob in image.blobs {
        let kind = if blob.is_manifest() {
            "manifests"
        } else {
            "blobs"
        };
        let base = format!("usr/share/nri-registry/v2/{REPOSITORY}/{kind}");
        if let Content::Bytes(bytes) = blob.content {
            if kind == "manifests" {
                files.push((format!("{base}/{TAG}"), 0o644, bytes.clone()));
            }
            files.push((format!("{base}/{}", blob.digest), 0o644, bytes));
        }
    }
    Ok(files)
}

/// A public image of the cache, by its pinned tag and index digest.
fn cached(image: &CachedImage) -> Repository {
    let pinned = image.pinned;
    Repository {
        name: pinned.repository.to_owned(),
        tags: vec![(pinned.tag.to_owned(), pinned.index.to_owned())],
        blobs: image
            .blobs
            .iter()
            .map(|blob| Blob {
                digest: blob.digest.clone(),
                media_type: blob.media_type.clone(),
                size: blob.size,
                content: Content::File(blob.path.clone()),
            })
            .collect(),
    }
}

/// Builds the image from `check` (a static x86_64 binary) and starts the
/// server with it and `images`; returns its port. It runs until xtask ends.
pub fn start(work: &Path, check: &Path, images: &[CachedImage]) -> Result<u16> {
    fs::create_dir_all(work)?;
    let check = fs::read(check).with_context(|| format!("read {}", check.display()))?;
    let mut repositories = vec![check_image(work, &check)?];
    add_cached(&mut repositories, images);
    listen(repositories)
}

/// A mirror with only the pinned public images (no synthetic check image).
pub fn start_cached(images: &[CachedImage]) -> Result<u16> {
    let mut repositories = Vec::new();
    add_cached(&mut repositories, images);
    listen(repositories)
}

fn add_cached(repositories: &mut Vec<Repository>, images: &[CachedImage]) {
    for image in images.iter().map(cached) {
        if let Some(repository) = repositories.iter_mut().find(|r| r.name == image.name) {
            repository.tags.extend(image.tags);
            repository.blobs.extend(image.blobs);
        } else {
            repositories.push(image);
        }
    }
}

fn listen(repositories: Vec<Repository>) -> Result<u16> {
    let repositories = Arc::new(repositories);
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        // A thread per connection: the VM fetches layers side by side, and
        // a large one must not hold the others back past their timeouts.
        for stream in listener.incoming().flatten() {
            let repositories = Arc::clone(&repositories);
            std::thread::spawn(move || serve(stream, &repositories));
        }
    });
    Ok(port)
}

/// The blob a request path names: `Some(None)` for `/v2/`, a manifest by tag
/// or digest, or a blob by digest.
fn find<'a>(repositories: &'a [Repository], path: &str) -> Option<Option<&'a Blob>> {
    if path == "/v2/" {
        return Some(None);
    }
    let rest = path.strip_prefix("/v2/")?;
    let (name, manifest, reference) = match rest.rsplit_once("/manifests/") {
        Some((name, reference)) => (name, true, reference),
        None => {
            let (name, digest) = rest.rsplit_once("/blobs/")?;
            (name, false, digest)
        }
    };
    let repository = repositories.iter().find(|r| r.name == name)?;
    let digest = repository
        .tags
        .iter()
        .find(|(tag, _)| manifest && tag == reference)
        .map_or(reference, |(_, digest)| digest.as_str());
    let blob = repository.blobs.iter().find(|b| b.digest == digest)?;
    (blob.is_manifest() == manifest).then_some(Some(blob))
}

/// One request per connection: `GET` or `HEAD` of `/v2/`, a manifest by tag
/// or digest, or a blob.
fn serve(mut stream: TcpStream, repositories: &[Repository]) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
    }
    let mut words = request.split_whitespace();
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let head = |status: &str, length: u64, extra: &str| {
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n{extra}\r\n")
    };
    match find(repositories, path) {
        Some(Some(blob)) => {
            let media_type = match blob.media_type.as_str() {
                "" => "application/octet-stream",
                other => other,
            };
            let extra = format!(
                "Content-Type: {media_type}\r\nDocker-Content-Digest: {}\r\n",
                blob.digest
            );
            stream.write_all(head("200 OK", blob.size, &extra).as_bytes())?;
            if method != "HEAD" {
                match &blob.content {
                    Content::Bytes(bytes) => stream.write_all(bytes)?,
                    Content::File(path) => {
                        let mut file = fs::File::open(path)?;
                        std::io::copy(&mut file, &mut stream)?;
                    }
                }
            }
        }
        Some(None) => stream.write_all(head("200 OK", 0, "").as_bytes())?,
        None => stream.write_all(head("404 Not Found", 0, "").as_bytes())?,
    }
    println!("registry: {method} {path}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    fn get(port: u16, path: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        String::from_utf8_lossy(&answer).into_owned()
    }

    #[test]
    fn the_image_is_served_by_tag_and_digest() {
        let work = util::target_dir().join("xtask/test-registry-unit");
        fs::create_dir_all(&work).unwrap();
        let check = work.join("check");
        fs::write(&check, b"\x7fELF not really").unwrap();
        let layer = work.join("cached-layer");
        fs::write(&layer, b"from the cache").unwrap();
        let cached = CachedImage {
            pinned: &crate::test_images::NGINX,
            blobs: vec![crate::test_images::CachedBlob {
                digest: "sha256:abc".to_owned(),
                media_type: String::new(),
                path: layer,
                size: 14,
            }],
        };
        let port = start(&work, &check, &[cached]).unwrap();
        let blob = get(port, "/v2/library/nginx/blobs/sha256:abc");
        assert!(blob.starts_with("HTTP/1.1 200"), "{blob}");
        assert!(blob.ends_with("\r\n\r\nfrom the cache"), "{blob}");
        assert!(get(port, "/v2/").starts_with("HTTP/1.1 200"));
        let manifest = get(port, &format!("/v2/{REPOSITORY}/manifests/{TAG}"));
        assert!(manifest.starts_with("HTTP/1.1 200"), "{manifest}");
        assert!(manifest.contains(MANIFEST), "{manifest}");
        let digest = manifest
            .lines()
            .find_map(|l| l.strip_prefix("Docker-Content-Digest: "))
            .unwrap()
            .to_owned();
        let again = get(port, &format!("/v2/{REPOSITORY}/manifests/{digest}"));
        assert!(again.starts_with("HTTP/1.1 200"));
        let body = manifest.split("\r\n\r\n").nth(1).unwrap();
        let layer = body.split("\"digest\":\"").nth(2).unwrap();
        let layer = &layer[..layer.find('"').unwrap()];
        let blob = get(port, &format!("/v2/{REPOSITORY}/blobs/{layer}"));
        assert!(blob.contains("bin/check"), "the layer has the program");
        assert!(get(port, "/v2/other/manifests/1").starts_with("HTTP/1.1 404"));
    }

    #[test]
    fn requests_find_the_blob_of_their_repository_and_kind() {
        let blob = |digest: &str, media_type: &str| Blob {
            digest: digest.to_owned(),
            media_type: media_type.to_owned(),
            size: 0,
            content: Content::Bytes(Vec::new()),
        };
        let repositories = [Repository {
            name: "library/x".to_owned(),
            tags: vec![("1".to_owned(), "sha256:i".to_owned())],
            blobs: vec![
                blob("sha256:i", "application/vnd.oci.image.index.v1+json"),
                blob("sha256:m", MANIFEST),
                blob("sha256:c", CONFIG),
                blob("sha256:l", ""),
            ],
        }];
        let digest = |path: &str| find(&repositories, path).map(|b| b.map(|b| b.digest.as_str()));
        assert_eq!(digest("/v2/"), Some(None));
        assert_eq!(digest("/v2/library/x/manifests/1"), Some(Some("sha256:i")));
        assert_eq!(
            digest("/v2/library/x/manifests/sha256:m"),
            Some(Some("sha256:m"))
        );
        assert_eq!(
            digest("/v2/library/x/blobs/sha256:c"),
            Some(Some("sha256:c"))
        );
        assert_eq!(
            digest("/v2/library/x/blobs/sha256:l"),
            Some(Some("sha256:l"))
        );
        // Each kind only where it belongs, and only in its repository.
        assert_eq!(digest("/v2/library/x/manifests/sha256:l"), None);
        assert_eq!(digest("/v2/library/x/blobs/sha256:m"), None);
        assert_eq!(digest("/v2/library/y/manifests/1"), None);
        assert_eq!(digest("/v2/x/manifests/1"), None);
        assert_eq!(digest("/v2/library/x/manifests/2"), None);
    }
}
