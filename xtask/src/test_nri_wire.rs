//! Independently check NRI framing and ttrpc against the pinned Go Stub.

use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::process::Command;

use anyhow::{Result, ensure};

use crate::util::{self, Pinned};

const SOURCE: Pinned = Pinned {
    url: "https://github.com/kubernetes-sigs/cri-tools/archive/refs/tags/v1.37.0.tar.gz",
    sha256: "ef81c240412a5b77b164ae6570857b7a0f347770031a697764ba5167389842d8",
    file: "cri-tools-v1.37.0-source.tar.gz",
};

pub fn run() -> Result<()> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "run the NRI wire probe in Linux x86-64 CI"
    );
    let trial = util::workspace_root().join("tests/nri-wire");
    let work = std::path::absolute(util::target_dir().join("nri-wire"))?;
    fs::create_dir_all(&work)?;
    let scratch = work.join(format!("check-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&scratch)?;
    for archive in [util::fetch(&SOURCE)?, util::fetch(&crate::kubelet::GO)?] {
        let mut tar = Command::new("tar");
        tar.arg("-xzf").arg(archive).arg("-C").arg(&scratch);
        util::run(tar)?;
    }

    let source = scratch.join("cri-tools-1.37.0");
    let oracle = scratch.join("go-nri-stub");
    let mut go = Command::new(scratch.join("go/bin/go"));
    go.current_dir(&source)
        .args(["build", "-trimpath", "-buildvcs=false", "-o"])
        .arg(&oracle)
        .arg(trial.join("stub.go"))
        .env_remove("GOROOT")
        .env("GOENV", "off")
        .env("GOTOOLCHAIN", "local")
        .env("GOFLAGS", "-mod=vendor")
        .env("GOPROXY", "off")
        .env("GOSUMDB", "off")
        .env("GOTELEMETRY", "off")
        .env("CGO_ENABLED", "0");
    util::run(go)?;

    let cargo = |verb: &str| {
        let mut command = Command::new(util::env_or("CARGO", "cargo"));
        command
            .arg(verb)
            .arg("--manifest-path")
            .arg(trial.join("Cargo.toml"))
            .arg("--locked")
            .env("NOK_NRI_SOURCE", &source)
            .env("CARGO_TARGET_DIR", work.join("cargo"));
        command
    };
    util::run(cargo("test"))?;
    let mut probe = cargo("run");
    probe.arg("--").arg(oracle).arg(scratch.join("nri.sock"));
    util::run(probe)
}
