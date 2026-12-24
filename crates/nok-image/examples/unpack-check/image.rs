//! The test image of `unpack-check`, built byte by byte into a new store:
//! a gzip bottom layer with files and the checker itself, a zstd middle
//! layer with a whiteout and an opaque directory, and a plain top layer.

use std::fs;
use std::io::Write;
use std::path::Path;

use nok_image::digest::{Algorithm, Digest};
use nok_image::store::{ImageRecord, Store};

const GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";
const TAR: &str = "application/vnd.oci.image.layer.v1.tar";
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

pub(super) const CAPABILITY_FIXTURE: &str = "usr/share/capability-fixture";
pub(super) const CAPABILITY_XATTR: &str = "security.capability";
// VFS capability revision 2, effective flag set, with CAP_NET_BIND_SERVICE.
pub(super) const FILE_CAPABILITY: [u8; 20] = [
    1, 0, 0, 2, // revision and flags
    0, 4, 0, 0, // permitted bits 0–31
    0, 0, 0, 0, // inheritable bits 0–31
    0, 0, 0, 0, // permitted bits 32–63
    0, 0, 0, 0, // inheritable bits 32–63
];

fn sha(bytes: &[u8]) -> Digest {
    Digest::of(Algorithm::Sha256, bytes)
}

/// A ustar header, data and padding. The group is the owner + 333.
fn entry(tar: &mut Vec<u8>, name: &str, flag: u8, mode: u32, owner: u32, link: &str, data: &[u8]) {
    let mut b = [0u8; 512];
    b[..name.len()].copy_from_slice(name.as_bytes());
    let octal = |b: &mut [u8], v: u64| {
        let text = format!("{v:0w$o}\0", w = b.len() - 1);
        b.copy_from_slice(text.as_bytes());
    };
    octal(&mut b[100..108], u64::from(mode));
    octal(&mut b[108..116], u64::from(owner));
    octal(&mut b[116..124], u64::from(owner + 333));
    octal(&mut b[124..136], data.len() as u64);
    octal(&mut b[136..148], 1_700_000_000);
    b[156] = flag;
    b[157..157 + link.len()].copy_from_slice(link.as_bytes());
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    b[148..156].fill(b' ');
    let sum: u32 = b.iter().map(|&x| u32::from(x)).sum();
    b[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    tar.extend_from_slice(&b);
    tar.extend_from_slice(data);
    tar.resize(tar.len().div_ceil(512) * 512, 0);
}

fn file(tar: &mut Vec<u8>, name: &str, data: &str) {
    entry(tar, name, b'0', 0o644, 0, "", data.as_bytes());
}

fn layer_tars() -> Result<[Vec<u8>; 3], String> {
    let me = fs::read("/proc/self/exe").map_err(|e| format!("read myself: {e}"))?;
    let mut bottom = Vec::new();
    for d in [
        "etc/",
        "var/",
        "var/cache/",
        "bin/",
        "home/",
        "usr/",
        "usr/share/",
    ] {
        entry(&mut bottom, d, b'5', 0o755, 0, "", b"");
    }
    file(&mut bottom, "etc/os", "base");
    file(&mut bottom, "etc/gone", "x");
    file(&mut bottom, "var/cache/old", "x");
    entry(&mut bottom, "bin/check", b'0', 0o755, 0, "", &me);
    entry(&mut bottom, "bin/su", b'0', 0o4755, 0, "", b"#!");
    entry(&mut bottom, "usr/share/data", b'0', 0o640, 123, "", b"d");
    let key = format!("SCHILY.xattr.{CAPABILITY_XATTR}");
    // The two length digits, space, equals sign and newline add five bytes.
    let len = key.len() + FILE_CAPABILITY.len() + 5;
    let mut pax = format!("{len} {key}=").into_bytes();
    pax.extend_from_slice(&FILE_CAPABILITY);
    pax.push(b'\n');
    entry(&mut bottom, "PaxHeader", b'x', 0o644, 0, "", &pax);
    file(&mut bottom, CAPABILITY_FIXTURE, "fixture");
    let mut middle = Vec::new();
    file(&mut middle, "etc/.wh.gone", "");
    file(&mut middle, "var/cache/.wh..wh..opq", "");
    file(&mut middle, "var/cache/new", "n");
    file(&mut middle, "etc/os", "middle");
    let mut top = Vec::new();
    file(&mut top, "etc/os", "top");
    entry(&mut top, "etc/link", b'2', 0o777, 0, "os", b"");
    for tar in [&mut bottom, &mut middle, &mut top] {
        tar.extend_from_slice(&[0; 1024]);
    }
    Ok([bottom, middle, top])
}

fn compress(media_type: &str, tar: &[u8]) -> Result<Vec<u8>, String> {
    Ok(match media_type {
        GZIP => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(tar).map_err(|e| e.to_string())?;
            e.finish().map_err(|e| e.to_string())?
        }
        ZSTD => ruzstd::encoding::compress_to_vec(tar, ruzstd::encoding::CompressionLevel::Fastest),
        _ => tar.to_vec(),
    })
}

/// The image in a new store under `work`; the store and its record.
pub fn image(work: &Path) -> Result<(Store, ImageRecord), String> {
    let store = Store::open(work.join("images")).map_err(|e| e.to_string())?;
    let mut layers = Vec::new();
    let mut diff_ids = Vec::new();
    for (tar, media_type) in layer_tars()?.iter().zip([GZIP, ZSTD, TAR]) {
        let blob = compress(media_type, tar)?;
        store.put(&sha(&blob), &blob).map_err(|e| e.to_string())?;
        layers.push(format!(
            r#"{{"mediaType":"{media_type}","digest":"{}","size":{}}}"#,
            sha(&blob),
            blob.len()
        ));
        diff_ids.push(format!("\"{}\"", sha(tar)));
    }
    let config = format!(
        r#"{{"architecture":"amd64","os":"linux","rootfs":{{"type":"layers","diff_ids":[{}]}}}}"#,
        diff_ids.join(",")
    );
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"{MANIFEST}","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{}]}}"#,
        sha(config.as_bytes()),
        config.len(),
        layers.join(",")
    );
    for bytes in [config.as_bytes(), manifest.as_bytes()] {
        store.put(&sha(bytes), bytes).map_err(|e| e.to_string())?;
    }
    let record = ImageRecord {
        reference: "unpack.test/check:1".to_owned(),
        top: sha(manifest.as_bytes()),
        top_media_type: MANIFEST.to_owned(),
        manifest: sha(manifest.as_bytes()),
        config: sha(config.as_bytes()),
    };
    Ok((store, record))
}
