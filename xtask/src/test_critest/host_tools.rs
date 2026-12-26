//! Host-only tools used by upstream validation and the CNI portmap plugin.
//! Extract only these regular files from verified distributions into the
//! test initramfs. Nothing is installed on the runner or in the OS rootfs.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::util::{self, Pinned};

// Base layer of registry.k8s.io/kube-proxy:v1.37.4 (linux/amd64), a Debian
// bookworm distroless image. It supplies nft 1.0.6.1, sleep and their libraries.
const BASE: Pinned = Pinned {
    url: "https://registry.k8s.io/v2/kube-proxy/blobs/sha256:efb3db7d4bb7fc1fa2e3de3f3aa9193d7ea99a24ce46ed06cf3298d851b16da6",
    sha256: "efb3db7d4bb7fc1fa2e3de3f3aa9193d7ea99a24ce46ed06cf3298d851b16da6",
    file: "kube-proxy-v1.37.4-amd64-base.tar.gz",
};
// ipcmk from the same Debian release (the HostIPC cases call this directly).
const UTIL_LINUX: Pinned = Pinned {
    url: "https://deb.debian.org/debian/pool/main/u/util-linux/util-linux_2.38.1-5+deb12u3_amd64.deb",
    sha256: "8eb241ff24b2e1ee9c0373f4fc9bc728b85bf5966c1496154df7da01c0e42f34",
    file: "util-linux_2.38.1-5+deb12u3_amd64.deb",
};

// Use the versioned members as regular files under their SONAMEs. The cpio
// writer needs no symlinks, and the test root needs no dynamic linker cache.
const LIBS: &[(&str, &str)] = &[
    ("libc.so.6", "libc.so.6"),
    ("libmnl.so.0.2.0", "libmnl.so.0"),
    ("libnftnl.so.11.6.0", "libnftnl.so.11"),
    ("libxtables.so.12.7.0", "libxtables.so.12"),
    ("libjansson.so.4.14.0", "libjansson.so.4"),
    ("libedit.so.2.0.70", "libedit.so.2"),
    ("libgmp.so.10.4.1", "libgmp.so.10"),
    ("libtinfo.so.6.4", "libtinfo.so.6"),
    ("libbsd.so.0.11.7", "libbsd.so.0"),
    ("libmd.so.0.0.5", "libmd.so.0"),
];

/// Entries for the test cpio archive (path, bytes).
pub fn files(work: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let base = util::fetch(&BASE)?;
    let deb = util::fetch(&UTIL_LINUX)?;
    let unpack = work.join("host-tools");
    fs::create_dir_all(&unpack)?;
    let mut tar = Command::new("tar");
    tar.arg("-xzf").arg(base).arg("-C").arg(&unpack).args([
        "usr/sbin/nft",
        "bin/sleep",
        "usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
    ]);
    for (source, _) in LIBS {
        tar.arg(format!("usr/lib/x86_64-linux-gnu/{source}"));
    }
    util::run(tar)?;
    let data = Command::new("ar")
        .arg("p")
        .arg(deb)
        .arg("data.tar.xz")
        .output()
        .context("read util-linux data archive")?;
    ensure!(
        data.status.success(),
        "ar failed: {}",
        String::from_utf8_lossy(&data.stderr)
    );
    let data_path = unpack.join("data.tar.xz");
    fs::write(&data_path, data.stdout)?;
    let mut tar = Command::new("tar");
    tar.arg("-xJf")
        .arg(data_path)
        .arg("-C")
        .arg(&unpack)
        .arg("./usr/bin/ipcmk");
    util::run(tar)?;

    let read = |path: &str| fs::read(unpack.join(path)).with_context(|| format!("read {path}"));
    let loader = read("usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2")?;
    let mut files = vec![
        ("usr/sbin/nft".to_owned(), read("usr/sbin/nft")?),
        ("usr/bin/sleep".to_owned(), read("bin/sleep")?),
        ("usr/bin/ipcmk".to_owned(), read("usr/bin/ipcmk")?),
        ("lib64/ld-linux-x86-64.so.2".to_owned(), loader.clone()),
        (
            "lib/x86_64-linux-gnu/ld-linux-x86-64.so.2".to_owned(),
            loader,
        ),
    ];
    for (source, destination) in LIBS {
        files.push((
            format!("lib/x86_64-linux-gnu/{destination}"),
            read(&format!("usr/lib/x86_64-linux-gnu/{source}"))?,
        ));
    }
    Ok(files)
}
