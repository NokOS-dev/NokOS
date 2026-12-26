//! `cargo xtask rootfs`: the read-only root filesystem (erofs) of the disk
//! image (ADR-015).
//!
//! Lays out the OS binaries, e2fsprogs (ADR-014), a few files in `/etc` and the
//! license notices in a staging directory, then packs it with mkfs.erofs. The
//! same inputs give the same bytes: times, UUID and owners are fixed. Runs in
//! the builder, which has mkfs.erofs.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::vm::Arch;
use crate::{cni, e2fsprogs, kernel, kubelet, util};

/// OS binaries in `/usr/bin`; nokctl runs on the operator's machine.
/// nok-mount comes with the nok-state package.
pub const BINARIES: &[&str] = &["nok-init", "nok-state", "nok-mount", "nokd"];
/// Names that run nok-mount (ADR-019, #97); kubelet looks them up in PATH.
const MOUNT_NAMES: &[&str] = &["mount", "umount"];
/// Mount points of the writable host paths that nok-init binds (ADR-020).
const HOST_MOUNT_POINTS: &[&str] = &[
    "etc/cni",
    "etc/cni/net.d",
    "etc/kubernetes",
    "opt",
    "opt/cni",
    "opt/cni/bin",
];
/// Empty, read-only folders that DaemonSets mount as hostPath without a type,
/// which the runtime cannot make on a read-only root. kube-proxy mounts
/// `/lib/modules`; the kernel has no modules (WBS 3.10).
const HOST_PATH_DIRS: &[&str] = &["lib", "lib/modules"];
/// UUID of the erofs filesystem, fixed for reproducible images.
const UUID: &str = "a6a80b5a-4dcd-429b-9b19-9ad309de9bdb";
/// Mount points: a read-only root cannot get them at boot.
const MOUNT_POINTS: &[&str] = &["dev", "proc", "sys", "run", "tmp", "var"];
pub const IMAGE: &str = "rootfs.erofs";
const MANIFEST: &str = "rootfs.manifest";
/// The Mozilla CA bundle of the builder's Debian `ca-certificates`, which
/// the registry client trusts (#69 decision 2), and its license notice
/// (MPL-2.0). Its version is the one the builder image was built with.
const CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
const CA_COPYRIGHT: &str = "/usr/share/doc/ca-certificates/copyright";

/// Outputs for `arch`; `NOK_IMAGE` overrides `target/image`. Outside the
/// Cargo target directory so that the builder and the host share it.
pub fn dir(arch: Arch) -> PathBuf {
    std::env::var_os("NOK_IMAGE")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::workspace_root().join("target").join("image"))
        .join(arch.name())
}

pub fn run(arch: Arch) -> Result<()> {
    check_arch(arch)?;
    crate::build(arch, false)?;
    let out = dir(arch);
    make(arch, &out)?;
    println!("{}", out.join(IMAGE).display());
    Ok(())
}

pub fn check_arch(arch: Arch) -> Result<()> {
    if !matches!(arch, Arch::X86_64) {
        bail!("disk images are x86_64 only for now (ADR-015)");
    }
    if !util::which("mkfs.erofs") {
        bail!(
            "mkfs.erofs not found; run this in the builder: `cargo xtask builder run cargo xtask rootfs`"
        );
    }
    Ok(())
}

/// One entry of the root filesystem.
#[derive(Debug)]
enum Entry {
    Dir,
    File { from: Source, mode: u32 },
    Link(&'static str),
}

#[derive(Debug)]
enum Source {
    Path(PathBuf),
    Text(String),
}

/// Builds `rootfs.erofs` and its manifest in `out` from binaries already built.
pub fn make(arch: Arch, out: &Path) -> Result<()> {
    make_with_kubelet_launcher(arch, out, None)
}

/// Builds a cluster-test rootfs with the original kubelet behind a test launcher.
pub(crate) fn make_with_kubelet_launcher(
    arch: Arch,
    out: &Path,
    launcher: Option<&Path>,
) -> Result<()> {
    let mut entries = entries(arch, &kernel::licenses(&out.join("linux-licenses"))?)?;
    if let Some(launcher) = launcher {
        let (path, _) = entries
            .iter_mut()
            .find(|(path, _)| path == "usr/bin/kubelet")
            .context("kubelet missing from cluster-test rootfs")?;
        *path = "usr/bin/kubelet-cadvisor-real".to_owned();
        entries.push((
            "usr/bin/kubelet".to_owned(),
            Entry::File {
                from: Source::Path(launcher.to_owned()),
                mode: 0o755,
            },
        ));
    }
    if let Some(bundle) = std::env::var_os("NOK_APPARMOR_BUNDLE") {
        let bundle = PathBuf::from(bundle);
        let destination = "usr/share/nokos/apparmor";
        entries.push((destination.to_owned(), Entry::Dir));
        for name in ["manifest.json", "policy.bin"] {
            let source = bundle.join(name);
            let metadata = fs::symlink_metadata(&source)
                .with_context(|| format!("read AppArmor bundle input {}", source.display()))?;
            if !metadata.is_file() {
                bail!(
                    "AppArmor bundle input {} must be a regular file",
                    source.display()
                );
            }
            entries.push((
                format!("{destination}/{name}"),
                Entry::File {
                    from: Source::Path(source),
                    mode: 0o644,
                },
            ));
        }
    }
    let staging = out.join("rootfs");
    if staging.exists() {
        fs::remove_dir_all(&staging).with_context(|| format!("remove {}", staging.display()))?;
    }
    fs::create_dir_all(&staging)?;
    let mut manifest = String::new();
    for (path, entry) in &entries {
        let target = staging.join(path);
        match entry {
            Entry::Dir => {
                fs::create_dir(&target)?;
                fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
                manifest.push_str(&format!("dir  0755 /{path}\n"));
            }
            Entry::File { from, mode } => {
                match from {
                    Source::Path(from) => {
                        fs::copy(from, &target)
                            .with_context(|| format!("copy {}", from.display()))?;
                    }
                    Source::Text(text) => fs::write(&target, text)?,
                }
                fs::set_permissions(&target, fs::Permissions::from_mode(*mode))?;
                manifest.push_str(&format!(
                    "file {mode:04o} /{path} {}\n",
                    util::sha256(&target)?
                ));
            }
            Entry::Link(to) => {
                symlink(to, &target)?;
                manifest.push_str(&format!("link      /{path} -> {to}\n"));
            }
        }
    }
    let image = out.join(IMAGE);
    let _ = fs::remove_file(&image);
    util::run(mkfs(&image, &staging))?;
    fs::write(out.join(MANIFEST), manifest)?;
    // For the image size targets: the CI log keeps it.
    let size = fs::metadata(&image)?.len();
    println!("{IMAGE}: {size} bytes ({:.1} MiB)", size as f64 / 1048576.0);
    Ok(())
}

fn mkfs(image: &Path, staging: &Path) -> Command {
    let mut cmd = Command::new("mkfs.erofs");
    // -T0 and --ignore-mtime: every time is 0. --all-root: owned by root.
    // -x-1: no extended attributes from the build machine. 4 KiB blocks
    // whatever the page size of the build machine.
    cmd.args([
        "-zlz4hc",
        "-b4096",
        "-T0",
        "--ignore-mtime",
        "--all-root",
        "-x-1",
        "-U",
        UUID,
        "--quiet",
    ])
    .arg(image)
    .arg(staging)
    .env("SOURCE_DATE_EPOCH", "0");
    cmd
}

/// Everything in the root filesystem, parents before children.
/// `linux` is the unpacked kernel source, for its license files.
fn entries(arch: Arch, linux: &Path) -> Result<Vec<(String, Entry)>> {
    let bin = util::target_dir().join(arch.musl_target()).join("release");
    let e2fs = e2fsprogs::dir();
    let file = |from: PathBuf, mode| Entry::File {
        from: Source::Path(from),
        mode,
    };
    let mut entries: Vec<(String, Entry)> = MOUNT_POINTS
        .iter()
        .map(|d| ((*d).to_owned(), Entry::Dir))
        .collect();
    for dir in [
        "etc",
        "etc/ssl",
        "etc/ssl/certs",
        "usr",
        "usr/bin",
        "usr/sbin",
        "usr/share",
        "usr/share/licenses",
        "usr/share/licenses/nokos",
        "usr/share/licenses/ca-certificates",
        "usr/share/licenses/e2fsprogs",
        "usr/share/licenses/linux",
        "usr/share/nokos",
        "usr/share/nokos/sbom",
    ] {
        entries.push((dir.to_owned(), Entry::Dir));
    }
    for dir in HOST_MOUNT_POINTS.iter().chain(HOST_PATH_DIRS) {
        entries.push(((*dir).to_owned(), Entry::Dir));
    }
    for name in BINARIES {
        entries.push((format!("usr/bin/{name}"), file(bin.join(name), 0o755)));
    }
    for name in MOUNT_NAMES {
        entries.push((format!("usr/bin/{name}"), Entry::Link("nok-mount")));
    }
    for name in e2fsprogs::PROGRAMS {
        let from = e2fs.join(arch.name()).join(name);
        entries.push((format!("usr/sbin/{name}"), file(from, 0o755)));
    }
    // The CNI plugins flannel calls (WBS 3.6, #94 decision 4).
    let cni = cni::dir().join(arch.name());
    for dir in [
        "usr/libexec",
        "usr/libexec/cni",
        "usr/share/licenses/cni-plugins",
    ] {
        entries.push((dir.to_owned(), Entry::Dir));
    }
    for name in cni::PLUGINS {
        entries.push((
            format!("usr/libexec/cni/{name}"),
            file(cni.join(name), 0o755),
        ));
    }
    entries.push((
        "usr/share/licenses/cni-plugins/LICENSE".to_owned(),
        file(cni.join(cni::LICENSE), 0o644),
    ));
    // kubelet built without cgo, supervised by nok-init (ADR-019, WBS 3.9).
    let kubelet = kubelet::dir().join(arch.name());
    for dir in ["usr/share/licenses/kubernetes", "usr/share/licenses/go"] {
        entries.push((dir.to_owned(), Entry::Dir));
    }
    for (name, path, mode) in kubelet::FILES {
        entries.push(((*path).to_owned(), file(kubelet.join(name), *mode)));
    }
    entries.push((
        "etc/os-release".to_owned(),
        Entry::File {
            from: Source::Text(os_release()),
            mode: 0o644,
        },
    ));
    // kubelet looks up its own user for user namespace mappings, with Go's
    // reader of these files (no cgo); without them it does not start.
    // No `kubelet` user: it then uses its default mappings.
    for (path, text) in [("etc/passwd", PASSWD), ("etc/group", GROUP)] {
        entries.push((
            path.to_owned(),
            Entry::File {
                from: Source::Text(text.to_owned()),
                mode: 0o644,
            },
        ));
    }
    // nokd writes the DNS servers there (WBS 1.6); musl reads it at every lookup.
    entries.push((
        "etc/resolv.conf".to_owned(),
        Entry::Link("../run/nok/resolv.conf"),
    ));
    // nokd writes the loopback and host names there; kubelet copies it into
    // host-network Pods.
    entries.push(("etc/hosts".to_owned(), Entry::Link("../run/nok/hosts")));
    // nokd keeps it on STATE and copies it there (#97).
    entries.push((
        "etc/machine-id".to_owned(),
        Entry::Link("../run/nok/machine-id"),
    ));
    entries.push((
        "etc/ssl/certs/ca-certificates.crt".to_owned(),
        file(PathBuf::from(CA_BUNDLE), 0o644),
    ));
    let licenses: [(&str, PathBuf); 4] = [
        ("nokos/LICENSE", util::workspace_root().join("LICENSE")),
        ("ca-certificates/copyright", PathBuf::from(CA_COPYRIGHT)),
        ("e2fsprogs/NOTICE", e2fs.join("src/NOTICE")),
        ("e2fsprogs/uuid-COPYING", e2fs.join("src/uuid-COPYING")),
    ];
    for (path, from) in licenses {
        entries.push((format!("usr/share/licenses/{path}"), file(from, 0o644)));
    }
    for path in kernel::LICENSE_FILES {
        let name = Path::new(path).file_name().context("license file")?;
        entries.push((
            format!("usr/share/licenses/linux/{}", name.to_string_lossy()),
            file(linux.join(path), 0o644),
        ));
    }
    for (path, text) in [
        ("usr/share/licenses/README", SOURCES_NOTE),
        ("usr/share/nokos/sbom/README", SBOM_NOTE),
    ] {
        entries.push((
            path.to_owned(),
            Entry::File {
                from: Source::Text(text.to_owned()),
                mode: 0o644,
            },
        ));
    }
    Ok(entries)
}

fn os_release() -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!("NAME=\"NokOS\"\nID=nokos\nVERSION_ID={version}\nPRETTY_NAME=\"NokOS {version}\"\n")
}

/// Only root and nobody: there is no login on the node (ADR-011).
const PASSWD: &str = "\
root:x:0:0:root:/root:/sbin/nologin
nobody:x:65534:65534:nobody:/nonexistent:/sbin/nologin
";
const GROUP: &str = "root:x:0:\nnobody:x:65534:\n";

const SOURCES_NOTE: &str = "\
The Linux kernel (on the EFI system partition) and e2fsprogs (mke2fs, e2fsck,
resize2fs in /usr/sbin) are licensed under the GNU General Public License,
version 2. Their complete source code, with the kernel configuration, is
published next to every NokOS disk image in the sources/ directory.
";

const SBOM_NOTE: &str = "\
The software bill of materials of this image will be placed here (Phase 4).
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parents_come_before_children() {
        let entries = entries(Arch::X86_64, Path::new("linux")).unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for (path, _) in &entries {
            if let Some((parent, _)) = path.rsplit_once('/') {
                assert!(seen.contains(parent), "{path} before {parent}");
            }
            assert!(seen.insert(path.as_str()), "{path} twice");
        }
    }

    #[test]
    fn cni_plugins_and_their_license_are_there() {
        let entries = entries(Arch::X86_64, Path::new("linux")).unwrap();
        let paths: Vec<_> = entries.iter().map(|(p, _)| p.as_str()).collect();
        for p in [
            "usr/libexec/cni/bridge",
            "usr/libexec/cni/host-local",
            "usr/libexec/cni/portmap",
            "usr/share/licenses/cni-plugins/LICENSE",
        ] {
            assert!(paths.contains(&p), "{p}");
        }
    }

    #[test]
    fn kubelet_and_its_notices_are_there() {
        let entries = entries(Arch::X86_64, Path::new("linux")).unwrap();
        let find = |path: &str| entries.iter().find(|(p, _)| p == path).map(|(_, e)| e);
        assert!(matches!(
            find("usr/bin/kubelet"),
            Some(Entry::File { mode: 0o755, .. })
        ));
        for notice in [
            "usr/share/licenses/kubernetes/LICENSE",
            "usr/share/licenses/go/LICENSE",
        ] {
            assert!(
                matches!(find(notice), Some(Entry::File { mode: 0o644, .. })),
                "{notice}"
            );
        }
    }

    #[test]
    fn node_host_files_are_there() {
        let entries = entries(Arch::X86_64, Path::new("linux")).unwrap();
        let find = |path: &str| entries.iter().find(|(p, _)| p == path).map(|(_, e)| e);
        for dir in [
            "etc/cni/net.d",
            "opt/cni/bin",
            "etc/kubernetes",
            "lib/modules",
        ] {
            assert!(matches!(find(dir), Some(Entry::Dir)), "{dir}");
        }
        for name in ["usr/bin/mount", "usr/bin/umount"] {
            assert!(
                matches!(find(name), Some(Entry::Link("nok-mount"))),
                "{name}"
            );
        }
        assert!(matches!(
            find("etc/machine-id"),
            Some(Entry::Link("../run/nok/machine-id"))
        ));
        assert!(matches!(
            find("etc/hosts"),
            Some(Entry::Link("../run/nok/hosts"))
        ));
        for path in ["etc/passwd", "etc/group"] {
            assert!(matches!(find(path), Some(Entry::File { .. })), "{path}");
        }
        assert!(!PASSWD.contains("kubelet") && PASSWD.starts_with("root:x:0:0:"));
    }

    #[test]
    fn os_release_names_nokos() {
        let text = os_release();
        assert!(text.starts_with("NAME=\"NokOS\"\nID=nokos\n"), "{text}");
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
    }
}
