//! `cargo xtask kubelet`: kubelet built from source without cgo (ADR-019,
//! WBS 3.9).
//!
//! The official kubelet is linked against glibc, which the root filesystem
//! does not have. This builds the same version from the pinned source with
//! the pinned Go, the official build tags and fixed version stamps, so that
//! every build gives the same bytes, and fails if they differ from
//! [`BUILT_SHA256`]. The result is kept in the cache (`NOK_CACHE_DIR`) and
//! copied to `target/kubelet/<arch>` with the license notices.
//!
//! Runs outside the builder, so that the runner's cache keeps it, and only on
//! Linux x86_64: x86_64 builds happen on the server (kvm.yml), never on a
//! laptop.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::util::{self, Pinned};
use crate::vm::Arch;

pub const VERSION: &str = "v1.37.4";
const COMMIT: &str = "f1f5c455cad34a306c94bf844cc68f5feb1ee861";
const MINOR: &str = "37";
/// When raising the version: also the CRI proto of the same tag, and all
/// four hashes below (ADR-019).
const SOURCE: Pinned = Pinned {
    url: "https://dl.k8s.io/v1.37.4/kubernetes-src.tar.gz",
    sha256: "458da57819e00d832c2bd7f96c73d87a4532c244b2a3543971115bab3dcee6ac",
    file: "kubernetes-src-v1.37.4.tar.gz",
};
pub(crate) const GO: Pinned = Pinned {
    url: "https://go.dev/dl/go1.26.11.linux-amd64.tar.gz",
    sha256: "9849f4e04ee35303714e34fbc3ac8ab44ea3e448a95aa182f91e3b9b79c710ec",
    file: "go1.26.11.linux-amd64.tar.gz",
};
/// Only for `--compare`: the official, dynamically linked build.
const OFFICIAL: Pinned = Pinned {
    url: "https://dl.k8s.io/release/v1.37.4/bin/linux/amd64/kubelet",
    sha256: "a5ff029af81e589483737d40bf1e1a755bdee0cc84eebddcb270999cfbe209cf",
    file: "kubelet-v1.37.4-linux-amd64.official",
};
/// What the build gives: the same bytes in the 3.3 spike (in the builder)
/// and on the runner.
const BUILT_SHA256: &str = "d10184d417c53f7714aa84d984fb9e0a0d61a886f0ca2a65dc9e40ba9566a621";
/// The tags of the official build; others change the size a lot (3.3).
const TAGS: &str = "selinux,notest,grpcnotrace";

/// Files in `target/kubelet/<arch>`, as (name, path in the root filesystem,
/// mode).
pub const FILES: &[(&str, &str, u32)] = &[
    ("kubelet", "usr/bin/kubelet", 0o755),
    ("LICENSE", "usr/share/licenses/kubernetes/LICENSE", 0o644),
    ("go-LICENSE", "usr/share/licenses/go/LICENSE", 0o644),
];

/// Where the result goes; `NOK_KUBELET` overrides it.
pub fn dir() -> PathBuf {
    std::env::var_os("NOK_KUBELET")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::workspace_root().join("target").join("kubelet"))
}

pub fn run(arch: Arch, compare: bool) -> Result<()> {
    if !matches!(arch, Arch::X86_64) {
        bail!("kubelet is built for x86_64 only for now (ADR-015)");
    }
    if !(cfg!(target_os = "linux") && cfg!(target_arch = "x86_64")) {
        bail!("build kubelet on the server (kvm.yml), not here: ADR-019");
    }
    let cached = util::cache_dir()?.join(format!("kubelet-{VERSION}-linux-amd64"));
    if !is_complete(&cached)? {
        build(&cached)?;
    }
    let out = dir().join(arch.name());
    if out.exists() {
        fs::remove_dir_all(&out).with_context(|| format!("remove {}", out.display()))?;
    }
    fs::create_dir_all(&out)?;
    for (name, _, _) in FILES {
        fs::copy(cached.join(name), out.join(name))?;
    }
    let size = fs::metadata(out.join("kubelet"))?.len();
    println!(
        "{} (kubelet {VERSION}, {size} bytes)",
        out.join("kubelet").display()
    );
    if compare {
        let official = util::fetch(&OFFICIAL)?;
        println!(
            "official kubelet {VERSION}: {} bytes, linked against glibc",
            fs::metadata(official)?.len()
        );
    }
    Ok(())
}

/// Whether the cache holds every file and the kubelet it built earlier.
fn is_complete(cached: &Path) -> Result<bool> {
    if FILES
        .iter()
        .any(|(name, _, _)| !cached.join(name).is_file())
    {
        return Ok(false);
    }
    Ok(util::sha256(&cached.join("kubelet"))? == BUILT_SHA256)
}

/// Builds kubelet into `cached`, from a fresh work directory that is removed
/// afterwards (the source and the Go cache take a few GB).
fn build(cached: &Path) -> Result<()> {
    let go = util::fetch(&GO)?;
    let source = util::fetch(&SOURCE)?;
    let work = util::target_dir().join("kubelet-build");
    if work.exists() {
        fs::remove_dir_all(&work).with_context(|| format!("remove {}", work.display()))?;
    }
    let src = work.join("src");
    fs::create_dir_all(&src)?;
    for (archive, into) in [(&go, &work), (&source, &src)] {
        let mut tar = Command::new("tar");
        tar.arg("-xzf").arg(archive).arg("-C").arg(into);
        util::run(tar)?;
    }
    let output = work.join("kubelet");
    util::run(go_build(&work, &output))?;
    if !crate::cni::is_static_elf(&fs::read(&output)?)? {
        bail!("{} is dynamically linked", output.display());
    }
    let built = util::sha256(&output)?;
    if built != BUILT_SHA256 {
        bail!(
            "kubelet {VERSION} built with SHA-256 {built}, expected {BUILT_SHA256}: \
             the build is not reproducible, or an input changed"
        );
    }
    let partial = cached.with_extension("partial");
    if partial.exists() {
        fs::remove_dir_all(&partial)?;
    }
    fs::create_dir_all(&partial)?;
    for (from, name) in [
        (output, "kubelet"),
        (src.join("LICENSE"), "LICENSE"),
        (work.join("go").join("LICENSE"), "go-LICENSE"),
    ] {
        fs::copy(&from, partial.join(name)).with_context(|| format!("copy {}", from.display()))?;
    }
    if cached.exists() {
        fs::remove_dir_all(cached)?;
    }
    fs::rename(&partial, cached)?;
    fs::remove_dir_all(&work)?;
    Ok(())
}

/// `go build` as the official release does it, without cgo, with every
/// setting from here rather than from the machine.
fn go_build(work: &Path, output: &Path) -> Command {
    let mut cmd = Command::new(work.join("go").join("bin").join("go"));
    cmd.current_dir(work.join("src"))
        .args(["build", "-trimpath", "-buildvcs=false"])
        .arg(format!("-tags={TAGS}"))
        .arg(format!("-ldflags={}", ldflags()))
        .arg("-o")
        .arg(output)
        .arg("./cmd/kubelet")
        .env_remove("GOROOT")
        .env("GOENV", "off")
        .env("GOTOOLCHAIN", "local")
        .env("GOFLAGS", "-mod=vendor")
        .env("GOPROXY", "off")
        .env("GOSUMDB", "off")
        .env("GOTELEMETRY", "off")
        .env("GOCACHE", work.join("gocache"))
        .env("GOPATH", work.join("gopath"))
        .env("CGO_ENABLED", "0")
        .env("GOOS", "linux")
        .env("GOARCH", "amd64");
    cmd
}

/// No symbols or build ID, and the version stamps `hack/lib/version.sh`
/// would set, with a fixed date.
fn ldflags() -> String {
    let mut flags = String::from("-s -w -buildid=");
    for package in [
        "k8s.io/component-base/version",
        "k8s.io/client-go/pkg/version",
    ] {
        for (name, value) in [
            ("gitVersion", VERSION),
            ("gitCommit", COMMIT),
            ("gitTreeState", "clean"),
            ("buildDate", "1970-01-01T00:00:00Z"),
            ("gitMajor", "1"),
            ("gitMinor", MINOR),
        ] {
            flags.push_str(&format!(" -X {package}.{name}={value}"));
        }
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_are_pinned_to_one_version() {
        for p in [SOURCE, GO, OFFICIAL] {
            assert_eq!(p.sha256.len(), 64, "{}", p.url);
            assert!(p.url.starts_with("https://"), "{}", p.url);
            // Cache names carry the version where the URL does not.
            assert!(
                p.file.contains(VERSION) || p.url.ends_with(p.file),
                "{}",
                p.file
            );
        }
        assert_eq!(BUILT_SHA256.len(), 64);
        assert!(SOURCE.url.contains(VERSION) && OFFICIAL.url.contains(VERSION));
        assert!(VERSION.starts_with(&format!("v1.{MINOR}.")));
    }

    #[test]
    fn ldflags_stamp_both_version_packages() {
        let flags = ldflags();
        assert!(flags.starts_with("-s -w -buildid= "));
        for package in ["component-base/version", "client-go/pkg/version"] {
            assert!(
                flags.contains(&format!("k8s.io/{package}.gitVersion={VERSION}")),
                "{flags}"
            );
        }
        assert_eq!(flags.matches(" -X ").count(), 12);
    }

    #[test]
    fn go_build_takes_nothing_from_the_machine() {
        let cmd = go_build(Path::new("/w"), Path::new("/w/kubelet"));
        let line = util::render(&cmd);
        assert!(line.contains("-tags=selinux,notest,grpcnotrace"), "{line}");
        assert!(line.ends_with("./cmd/kubelet"), "{line}");
        let envs: Vec<_> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for (key, value) in [
            ("CGO_ENABLED", "0"),
            ("GOFLAGS", "-mod=vendor"),
            ("GOPROXY", "off"),
        ] {
            assert!(
                envs.contains(&(key.to_owned(), Some(value.to_owned()))),
                "{key}"
            );
        }
        assert!(envs.contains(&("GOROOT".to_owned(), None)));
    }
}
