//! Writing layers into a directory: ordinary entries, then layers built to
//! escape it or exhaust the node (#73 decision 2). Linux only, as a user;
//! whiteouts and owners need root and are checked in the server VM.

#![cfg(target_os = "linux")]

mod tarball;

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nok_image::manifest::Compression;
use nok_image::unpack::apply::{Options, UnpackError, Unpacked, apply};
use nok_image::unpack::path::PathError;
use nok_image::unpack::stream::{Measured, TooBig, decode};
use rustix::fd::AsFd;
use tarball::{Head, Tar};

const USER: Options = Options { owners: false };

/// `<tmp>/layer` to unpack into and `<tmp>/outside` with one file that
/// must never change.
struct Dirs {
    base: PathBuf,
}

impl Dirs {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("nok-unpack-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("layer")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::write(base.join("outside/secret"), b"keep").unwrap();
        Self { base }
    }

    fn layer(&self) -> PathBuf {
        self.base.join("layer")
    }

    fn apply(&self, tar: &[u8]) -> Result<Unpacked, UnpackError> {
        let root = File::open(self.layer()).unwrap();
        apply(root.as_fd(), tar, USER)
    }

    /// The outside directory holds only its file, unchanged.
    fn untouched(&self) {
        let names: Vec<_> = fs::read_dir(self.base.join("outside"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["secret"]);
        assert_eq!(fs::read(self.base.join("outside/secret")).unwrap(), b"keep");
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn read_link(p: &Path) -> String {
    fs::read_link(p).unwrap().to_string_lossy().into_owned()
}

#[test]
fn an_ordinary_layer() {
    let d = Dirs::new("ordinary");
    let mut tar = Tar::new();
    tar.dir("usr/")
        .pax(&[
            ("SCHILY.xattr.user.note", b"hello"),
            ("SCHILY.xattr.trusted.overlay.opaque", b"y"),
            ("SCHILY.xattr.security.capability", b"\x01"),
        ])
        .entry(
            Head {
                mode: 0o4755,
                ..Head::new(b"usr/bin/tool", b'0')
            },
            b"#!/bin/true\n",
        )
        .symlink("usr/bin/alias", "tool")
        .hardlink("usr/bin/same", "usr/bin/tool")
        .entry(Head::new(b"run/pipe", b'6'), b"")
        .entry(Head::new(b"dev/sda", b'4'), b"")
        .file("/etc/abs", b"leading slash dropped");
    let done = d.apply(&tar.finish()).unwrap();
    assert_eq!(done.entries, 7);
    assert_eq!(done.devices_skipped, 1);
    assert_eq!(
        done.xattrs_dropped, 2,
        "trusted.* and, as a user, capabilities"
    );

    let layer = d.layer();
    let tool = fs::metadata(layer.join("usr/bin/tool")).unwrap();
    assert_eq!(tool.permissions().mode() & 0o7777, 0o4755);
    assert_eq!(tool.mtime(), 1_700_000_000);
    assert_eq!(
        fs::read(layer.join("usr/bin/tool")).unwrap(),
        b"#!/bin/true\n"
    );
    let mut note = [0u8; 16];
    let n = rustix::fs::getxattr(layer.join("usr/bin/tool"), "user.note", &mut note).unwrap();
    assert_eq!(&note[..n], b"hello");
    assert_eq!(read_link(&layer.join("usr/bin/alias")), "tool");
    assert_eq!(
        fs::metadata(layer.join("usr/bin/same")).unwrap().ino(),
        tool.ino()
    );
    assert!(
        fs::symlink_metadata(layer.join("run/pipe"))
            .unwrap()
            .file_type()
            .is_fifo()
    );
    assert!(!layer.join("dev/sda").exists());
    assert!(layer.join("etc/abs").is_file());
    assert_eq!(
        fs::metadata(layer.join("usr")).unwrap().mtime(),
        1_700_000_000
    );
    d.untouched();
}

#[test]
fn dot_dot_is_refused() {
    let d = Dirs::new("dotdot");
    for name in ["../outside/evil", "a/../../outside/evil", "./../x"] {
        let tar = Tar::new().file(name, b"evil").finish();
        let err = d.apply(&tar).unwrap_err();
        assert!(
            matches!(err, UnpackError::Path(PathError::Parent(_))),
            "{name}: {err}"
        );
    }
    let mut tar = Tar::new();
    tar.pax(&[("path", b"../../outside/evil")])
        .file("x", b"evil");
    assert!(d.apply(&tar.finish()).is_err());
    d.untouched();
}

#[test]
fn symbolic_links_are_never_followed_out() {
    let d = Dirs::new("symlinks");
    let outside = d.base.join("outside");
    let cases: Vec<Vec<u8>> = vec![
        // Absolute link, then a file below it.
        Tar::new()
            .symlink("a", outside.to_str().unwrap())
            .file("a/evil", b"x")
            .finish(),
        // Relative link going up.
        Tar::new()
            .symlink("b", "../outside")
            .file("b/evil", b"x")
            .finish(),
        // A link to a link, then a directory below.
        Tar::new().symlink("c", "b").dir("c/evil/").finish(),
        // A link as a whiteout's directory.
        Tar::new()
            .symlink("e", "../outside")
            .file("e/.wh.secret", b"")
            .finish(),
        // An opaque marker through a link.
        Tar::new()
            .symlink("f", "../outside")
            .file("f/.wh..wh..opq", b"")
            .finish(),
    ];
    for tar in cases {
        let err = d.apply(&tar).unwrap_err();
        assert!(matches!(err, UnpackError::Io { .. }), "{err}");
    }
    // A file over an existing link replaces the link, not its target.
    let tar = Tar::new()
        .symlink("g", "../outside/secret")
        .file("g", b"replaced")
        .finish();
    d.apply(&tar).unwrap();
    assert_eq!(fs::read(d.layer().join("g")).unwrap(), b"replaced");
    d.untouched();
}

#[test]
fn hard_links_stay_inside_the_layer() {
    let d = Dirs::new("hardlinks");
    let outside = d.base.join("outside/secret");
    let cases = [
        Tar::new().hardlink("h", "../outside/secret").finish(),
        Tar::new().hardlink("h", outside.to_str().unwrap()).finish(),
        Tar::new()
            .symlink("s", "../outside")
            .hardlink("h", "s/secret")
            .finish(),
        Tar::new().hardlink("h", "missing").finish(),
    ];
    for tar in cases {
        assert!(d.apply(&tar).is_err());
    }
    assert_eq!(fs::metadata(&outside).unwrap().nlink(), 1);
    d.untouched();
}

#[test]
fn entries_replace_each_other() {
    let d = Dirs::new("replace");
    let tar = Tar::new()
        .dir("x/")
        .file("x/inner", b"1")
        .file("x", b"now a file")
        .file("y", b"a file")
        .dir("y/")
        .file("y/inner", b"2")
        .dir("z/")
        .file("z/kept", b"3")
        .dir("z/")
        .finish();
    d.apply(&tar).unwrap();
    let layer = d.layer();
    assert_eq!(fs::read(layer.join("x")).unwrap(), b"now a file");
    assert_eq!(fs::read(layer.join("y/inner")).unwrap(), b"2");
    assert_eq!(fs::read(layer.join("z/kept")).unwrap(), b"3");
}

#[test]
fn bad_whiteout_names_are_refused() {
    let d = Dirs::new("whiteouts");
    for name in ["a/.wh..wh.plnk", "a/.wh.", ".wh..wh..opqx"] {
        let tar = Tar::new().file(name, b"").finish();
        assert!(matches!(d.apply(&tar), Err(UnpackError::Path(_))), "{name}");
    }
}

#[test]
fn a_decompression_bomb_stops_early() {
    let d = Dirs::new("bomb");
    let tar = Tar::new().file("zeros", &vec![0u8; 4 << 20]).finish();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gz.write_all(&tar).unwrap();
    let blob = gz.finish().unwrap();
    assert!(blob.len() < 64 << 10, "small blob: {}", blob.len());

    let mut stream = Measured::new(decode(Compression::Gzip, &blob[..]), 1 << 20);
    let root = File::open(d.layer()).unwrap();
    let err = apply(root.as_fd(), &mut stream, USER).unwrap_err();
    let UnpackError::Io { source, .. } = &err else {
        panic!("{err}");
    };
    assert!(source.get_ref().is_some_and(|e| e.is::<TooBig>()), "{err}");
    let written = fs::metadata(d.layer().join("zeros")).unwrap().len();
    assert!(written <= 1 << 20, "{written}");
}
