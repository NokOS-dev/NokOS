//! A small read-only registry for `cargo xtask test vm` (WBS 2.13, #52
//! decision 6), on 127.0.0.1 only. The VM reaches it through the gateway of
//! the QEMU user network, as a mirror in its machine configuration. No public
//! registry is used.
//!
//! It serves one image, [`REPOSITORY`]:[`TAG`]: one plain tar layer with the
//! `vm-check` example of nok-runtime as `/bin/check`, whose `payload` modes
//! the test runs (`sleep` by default).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;

use anyhow::{Context, Result};

use crate::util;

/// The registry name the VM uses; its mirror is this server.
pub const REGISTRY: &str = "test.local";
pub const REPOSITORY: &str = "nokos/check";
pub const TAG: &str = "1";
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";

/// One content-addressed blob.
struct Blob {
    digest: String,
    media_type: &'static str,
    bytes: Vec<u8>,
}

impl Blob {
    fn new(work: &Path, media_type: &'static str, bytes: Vec<u8>) -> Result<Self> {
        let path = work.join("blob");
        fs::write(&path, &bytes)?;
        let digest = format!("sha256:{}", util::sha256(&path)?);
        Ok(Self {
            digest,
            media_type,
            bytes,
        })
    }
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

/// The image's blobs: manifest first, then config and layer.
fn image(work: &Path, check: &[u8]) -> Result<Vec<Blob>> {
    let mut tar = Vec::new();
    for dir in ["bin/", "tmp/", "etc/"] {
        entry(&mut tar, dir, true, 0o755, b"");
    }
    entry(&mut tar, "bin/check", false, 0o755, check);
    tar.extend_from_slice(&[0; 1024]);
    let layer = Blob::new(work, LAYER, tar)?;
    let config = format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"Env":["PATH=/bin"],"Cmd":["/bin/check","payload","sleep"],"WorkingDir":"/tmp"}},"rootfs":{{"type":"layers","diff_ids":["{}"]}}}}"#,
        layer.digest
    );
    let config = Blob::new(work, CONFIG, config.into_bytes())?;
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"{MANIFEST}","config":{{"mediaType":"{CONFIG}","digest":"{}","size":{}}},"layers":[{{"mediaType":"{LAYER}","digest":"{}","size":{}}}]}}"#,
        config.digest,
        config.bytes.len(),
        layer.digest,
        layer.bytes.len()
    );
    let manifest = Blob::new(work, MANIFEST, manifest.into_bytes())?;
    Ok(vec![manifest, config, layer])
}

/// Builds the image from `check` (a static x86_64 binary) and starts the
/// server; returns its port. It runs until xtask ends.
pub fn start(work: &Path, check: &Path) -> Result<u16> {
    fs::create_dir_all(work)?;
    let check = fs::read(check).with_context(|| format!("read {}", check.display()))?;
    let blobs = image(work, &check)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = serve(stream, &blobs);
        }
    });
    Ok(port)
}

/// One request per connection: `GET` or `HEAD` of `/v2/`, a manifest by tag
/// or digest, or a blob.
fn serve(mut stream: TcpStream, blobs: &[Blob]) -> Result<()> {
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
    let manifests = format!("/v2/{REPOSITORY}/manifests/");
    let blobs_path = format!("/v2/{REPOSITORY}/blobs/");
    let found = if path == "/v2/" {
        Some(None)
    } else if let Some(reference) = path.strip_prefix(&manifests) {
        let manifest = &blobs[0];
        (reference == TAG || reference == manifest.digest).then_some(Some(manifest))
    } else if let Some(digest) = path.strip_prefix(&blobs_path) {
        blobs.iter().find(|b| b.digest == digest).map(Some)
    } else {
        None
    };
    let head = |status: &str, length: usize, extra: &str| {
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n{extra}\r\n")
    };
    match found {
        Some(Some(blob)) => {
            let extra = format!(
                "Content-Type: {}\r\nDocker-Content-Digest: {}\r\n",
                blob.media_type, blob.digest
            );
            stream.write_all(head("200 OK", blob.bytes.len(), &extra).as_bytes())?;
            if method != "HEAD" {
                stream.write_all(&blob.bytes)?;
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
        let port = start(&work, &check).unwrap();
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
}
