//! critest's upstream parallel mode invokes the Ginkgo CLI as a separate
//! binary. Build it and the guest critest from the same pinned sources.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Result, ensure};

use crate::util::{self, Pinned};

const SOURCE: Pinned = Pinned {
    url: "https://github.com/kubernetes-sigs/cri-tools/archive/refs/tags/v1.37.0.tar.gz",
    sha256: "ef81c240412a5b77b164ae6570857b7a0f347770031a697764ba5167389842d8",
    file: "cri-tools-v1.37.0-source.tar.gz",
};

pub fn build(work: &Path) -> Result<()> {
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
    let result = (|| {
        // The guest allowlist accepts exactly one identity per index. Change
        // only the registered name, keeping the original indices and Stub.
        let path = build.join("cri-tools-1.37.0/pkg/validate/nri_util_linux.go");
        let original = fs::read_to_string(&path)?;
        let option = "stub.WithPluginName(pluginName)";
        ensure!(
            original.matches(option).count() == 1,
            "unexpected cri-tools NRI plugin registration source"
        );
        fs::write(
            path,
            original.replace(option, r#"stub.WithPluginName("critest-" + pluginIdx)"#),
        )?;
        // go test -c omits dependency metadata for a package with only test
        // files. Give the main package an ordinary import so the pinned Stub
        // can discover its module version through debug.ReadBuildInfo.
        fs::write(
            build.join("cri-tools-1.37.0/cmd/critest/nok_nri_buildinfo.go"),
            "package main\n\nimport _ \"github.com/containerd/nri/pkg/version\"\n",
        )?;
        build_binary(
            &build,
            &work.join("ginkgo"),
            &["build"],
            "github.com/onsi/ginkgo/v2/ginkgo",
        )?;
        let critest = work.join("critest");
        build_binary(&build, &critest, &["test", "-c"], "./cmd/critest")?;
        let mut go = Command::new(build.join("go/bin/go"));
        go.args(["version", "-m"])
            .arg(critest)
            .env("GOENV", "off")
            .env("GOTOOLCHAIN", "local");
        let build_info = util::output(go)?;
        fs::write(work.join("nri-build-info.txt"), &build_info)?;
        ensure!(
            build_info.lines().any(|line| {
                let mut fields = line.split_whitespace();
                fields.next() == Some("dep")
                    && fields.next() == Some("github.com/containerd/nri")
                    && fields.next() == Some("v0.12.2")
            }),
            "critest build information lacks the pinned NRI v0.12.2 dependency"
        );
        println!("critest build information: github.com/containerd/nri v0.12.2");
        Ok(())
    })();
    fs::remove_dir_all(&build)?;
    result
}

fn build_binary(build: &Path, output: &Path, action: &[&str], package: &str) -> Result<()> {
    let output = std::path::absolute(output)?;
    let mut go = Command::new(build.join("go/bin/go"));
    go.current_dir(build.join("cri-tools-1.37.0"))
        .args(action)
        .args([
            "-p=2",
            "-trimpath",
            "-buildvcs=false",
            "-ldflags=-s -w -buildid=",
            "-o",
        ])
        .arg(&output)
        .arg(package)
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
    util::run(go)?;
    ensure!(
        crate::cni::is_static_elf(&fs::read(&output)?)?,
        "{} must be static",
        output.display()
    );
    println!("{} SHA-256 {}", output.display(), util::sha256(&output)?);
    Ok(())
}
