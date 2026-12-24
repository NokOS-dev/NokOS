//! Extract the pinned parser and its userspace requirements for the VM only.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::util::{self, Pinned};

const APPARMOR: Pinned = Pinned {
    url: "https://deb.debian.org/debian/pool/main/a/apparmor/apparmor_3.0.8-3_amd64.deb",
    sha256: "8185d7f9c14618bca0e0230f71b33f87a316182e35f569b4f25e1159904778b2",
    file: "apparmor_3.0.8-3_amd64.deb",
};
// Debian bookworm base layer of kube-proxy:v1.37.4 (linux/amd64).
const BOOKWORM: Pinned = Pinned {
    url: "https://registry.k8s.io/v2/kube-proxy/blobs/sha256:efb3db7d4bb7fc1fa2e3de3f3aa9193d7ea99a24ce46ed06cf3298d851b16da6",
    sha256: "efb3db7d4bb7fc1fa2e3de3f3aa9193d7ea99a24ce46ed06cf3298d851b16da6",
    file: "kube-proxy-v1.37.4-amd64-base.tar.gz",
};
const TOOL_DIR: &str = "usr/libexec/nok-test/apparmor";
const LIB_DIR: &str = "usr/lib/x86_64-linux-gnu";
const LOADER: &str = "ld-linux-x86-64.so.2";

pub fn files(work: &Path) -> Result<Vec<(String, u32, Vec<u8>)>> {
    let unpack = work.join("apparmor-tools");
    fs::create_dir_all(&unpack)?;
    let archive = Command::new("ar")
        .args(["p"])
        .arg(util::fetch(&APPARMOR)?)
        .arg("data.tar.xz")
        .output()
        .context("read the AppArmor package archive")?;
    ensure!(
        archive.status.success(),
        "unpack AppArmor package: {}",
        String::from_utf8_lossy(&archive.stderr)
    );
    let data = unpack.join("data.tar.xz");
    fs::write(&data, archive.stdout)?;
    let mut tar = Command::new("tar");
    tar.arg("-xJf").arg(data).arg("-C").arg(&unpack).args([
        "./sbin/apparmor_parser",
        "./etc/apparmor/parser.conf",
        "./usr/share/apparmor-features/features",
        "./etc/apparmor.d/abi",
        "./etc/apparmor.d/abstractions",
        "./etc/apparmor.d/tunables",
    ]);
    util::run(tar)?;

    let mut tar = Command::new("tar");
    tar.arg("-xzf")
        .arg(util::fetch(&BOOKWORM)?)
        .arg("-C")
        .arg(&unpack)
        .args([
            format!("{LIB_DIR}/{LOADER}"),
            format!("{LIB_DIR}/libc.so.6"),
        ]);
    util::run(tar)?;

    let mut files = Vec::new();
    for (source, destination, mode) in [
        ("sbin/apparmor_parser".to_owned(), "apparmor_parser", 0o755),
        (format!("{LIB_DIR}/{LOADER}"), LOADER, 0o755),
        (format!("{LIB_DIR}/libc.so.6"), "libc.so.6", 0o644),
    ] {
        files.push((
            format!("{TOOL_DIR}/{destination}"),
            mode,
            fs::read(unpack.join(source))?,
        ));
    }
    // Keep the package's default feature ABI and its parser configuration.
    for path in [
        "etc/apparmor/parser.conf",
        "usr/share/apparmor-features/features",
    ] {
        files.push((path.to_owned(), 0o644, fs::read(unpack.join(path))?));
    }
    let includes = unpack.join("etc/apparmor.d");
    include_tree(&includes, &includes, &mut files)?;
    Ok(files)
}

fn include_tree(root: &Path, dir: &Path, files: &mut Vec<(String, u32, Vec<u8>)>) -> Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_unstable_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let name = path.strip_prefix(root)?;
            files.push((
                format!("{TOOL_DIR}/include/{}", name.display()),
                0o040755,
                Vec::new(),
            ));
            include_tree(root, &path, files)?;
        } else {
            ensure!(
                kind.is_file(),
                "unexpected policy include {}",
                path.display()
            );
            let name = path.strip_prefix(root)?;
            files.push((
                format!("{TOOL_DIR}/include/{}", name.display()),
                0o644,
                fs::read(&path)?,
            ));
        }
    }
    Ok(())
}
