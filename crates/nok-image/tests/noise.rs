//! A cheap stand-in for the fuzzer (WBS 2.7): the four entry points that read
//! what a registry sends never panic, whatever the input.

use nok_image::config::parse_config;
use nok_image::digest::Digest;
use nok_image::manifest::parse_manifest;
use nok_image::reference::Reference;

/// xorshift: the same inputs on every run.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[(self.next() % from.len() as u64) as usize]
    }
}

/// Pieces that make up likely inputs, so mutations reach deep into parsing.
const PIECES: &[&str] = &[
    "{",
    "}",
    "[",
    "]",
    ",",
    ":",
    "\"",
    "\\",
    "null",
    "-1",
    "2",
    "1e999",
    "18446744073709551616",
    "\"schemaVersion\"",
    "\"mediaType\"",
    "\"manifests\"",
    "\"config\"",
    "\"layers\"",
    "\"digest\"",
    "\"size\"",
    "\"platform\"",
    "\"rootfs\"",
    "\"diff_ids\"",
    "\"Env\"",
    "\"sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\"",
    "\"application/vnd.oci.image.index.v1+json\"",
    "\"application/vnd.oci.image.manifest.v1+json\"",
    "\"application/vnd.oci.image.layer.v1.tar+gzip\"",
    "\u{0}",
    "\u{ffff}",
    "é",
    "docker.io/",
    "library/",
    "localhost:5000/",
    ":",
    "@",
    "sha256:",
    "/",
    ".",
    "-",
    "_",
    "a",
];

#[test]
fn random_input_never_panics() {
    let mut noise = Noise(0x2545_f491_4f6c_dd1d);
    for _ in 0..30_000 {
        let pieces = noise.next() % 40;
        let text: String = (0..pieces).map(|_| noise.pick(PIECES)).collect();
        let _ = parse_manifest(text.as_bytes(), None);
        let _ = parse_manifest(text.as_bytes(), Some(noise.pick(PIECES)));
        let _ = parse_config(text.as_bytes());
        let _ = Reference::parse(&text);
        let _ = Digest::parse(&text);
        let bytes: Vec<u8> = (0..noise.next() % 64).map(|_| noise.next() as u8).collect();
        let _ = parse_manifest(&bytes, None);
        let _ = parse_config(&bytes);
        let lossy = String::from_utf8_lossy(&bytes);
        let _ = Reference::parse(&lossy);
        let _ = Digest::parse(&lossy);
    }
}
