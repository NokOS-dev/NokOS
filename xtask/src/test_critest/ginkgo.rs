//! critest's upstream parallel mode invokes the Ginkgo CLI as a separate
//! binary. Build the exact vendored CLI from the pinned cri-tools release.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, ensure};

use crate::util::{self, Pinned};

const SOURCE: Pinned = Pinned {
    url: "https://github.com/kubernetes-sigs/cri-tools/archive/refs/tags/v1.37.0.tar.gz",
    sha256: "ef81c240412a5b77b164ae6570857b7a0f347770031a697764ba5167389842d8",
    file: "cri-tools-v1.37.0-source.tar.gz",
};

pub fn build(work: &Path) -> Result<PathBuf> {
    let source = util::fetch(&SOURCE)?;
    let go = util::fetch(&crate::kubelet::GO)?;
    let build = std::path::absolute(work.join("ginkgo-build"))?;
    if build.exists() {
        fs::remove_dir_all(&build)?;
    }
    fs::create_dir_all(&build)?;
    for archive in [source, go] {
        let mut tar = Command::new("tar");
        tar.arg("-xzf").arg(archive).arg("-C").arg(&build);
        util::run(tar)?;
    }
    let output = std::path::absolute(work.join("ginkgo"))?;
    let mut go = Command::new(build.join("go/bin/go"));
    go.current_dir(build.join("cri-tools-1.37.0"))
        .args([
            "build",
            "-p=2",
            "-trimpath",
            "-buildvcs=false",
            "-ldflags=-s -w -buildid=",
            "-o",
        ])
        .arg(&output)
        .arg("github.com/onsi/ginkgo/v2/ginkgo")
        .env_remove("GOROOT")
        .env("GOENV", "off")
        .env("GOTOOLCHAIN", "local")
        .env("GOFLAGS", "-mod=vendor")
        .env("GOPROXY", "off")
        .env("GOSUMDB", "off")
        .env("GOTELEMETRY", "off")
        .env("GOCACHE", build.join("gocache"))
        .env("GOPATH", build.join("gopath"))
        .env("CGO_ENABLED", "0")
        .env("GOOS", "linux")
        .env("GOARCH", "amd64");
    let result = util::run(go);
    fs::remove_dir_all(&build)?;
    result?;
    ensure!(
        crate::cni::is_static_elf(&fs::read(&output)?)?,
        "Ginkgo must be static"
    );
    println!("Ginkgo v2.32.1 SHA-256 {}", util::sha256(&output)?);
    Ok(output)
}
