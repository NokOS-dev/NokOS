//! Runs the pinned upstream NRI Go Stub and real nokd inside a KVM guest.

use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::test_vm::{built_kernel, config_drive, initramfs, read_lossy};
use crate::util::{self, Pinned};
use crate::vm::{self, Arch, DirectBoot};

const SOURCE: Pinned = Pinned {
    url: "https://github.com/kubernetes-sigs/cri-tools/archive/refs/tags/v1.37.0.tar.gz",
    sha256: "ef81c240412a5b77b164ae6570857b7a0f347770031a697764ba5167389842d8",
    file: "cri-tools-v1.37.0-source.tar.gz",
};

const CONFIG: &str = "version: 1\n\
    nri:\n\x20 plugins:\n\x20   - {name: nokos-gate, index: '00', required: true}\n\
    \x20   - {name: nokos-observer, index: '10'}\n\
    registries:\n\x20 mirrors:\n\x20   test.local: [http://127.0.0.1:5050]\n\
    \x20 insecure: ['127.0.0.1:5050']\n";

pub fn run() -> Result<()> {
    util::require_kvm("cargo xtask test nri")?;
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "the NRI VM uses the x86_64 builder"
    );
    let target = util::target_dir();
    let work = std::path::absolute(target.join("xtask/test-nri"))?;
    fs::create_dir_all(&work)?;
    let guest = build_guest(&work)?;
    let tuple = Arch::X86_64.musl_target();
    let release = target.join(tuple).join("release");
    let mut cargo = Command::new(util::env_or("CARGO", "cargo"));
    cargo.current_dir(util::workspace_root()).args([
        "build",
        "--locked",
        "--release",
        "--target",
        tuple,
        "--package",
        "nok-init",
        "--example",
        "supervised",
        "--example",
        "tmpfs-root",
        "--package",
        "nok-runtime",
        "--example",
        "vm-check",
    ]);
    util::run(cargo)?;
    let examples = release.join("examples");
    let read = |path: PathBuf| fs::read(&path).with_context(|| format!("read {}", path.display()));
    let mut files = vec![
        ("init".to_owned(), 0o755, read(release.join("nok-init"))?),
        (
            "tmpfs-root".to_owned(),
            0o755,
            read(examples.join("tmpfs-root"))?,
        ),
        (
            "usr/bin/nokd".to_owned(),
            0o755,
            read(examples.join("supervised"))?,
        ),
        (
            "usr/bin/nokd-real".to_owned(),
            0o755,
            read(release.join("nokd"))?,
        ),
        ("usr/bin/nri-check".to_owned(), 0o755, read(guest)?),
        (
            "usr/bin/mount".to_owned(),
            0o755,
            read(release.join("nok-mount"))?,
        ),
        (
            "usr/bin/umount".to_owned(),
            0o755,
            read(release.join("nok-mount"))?,
        ),
    ];
    files.extend(crate::test_registry::guest_files(
        &work,
        &read(examples.join("vm-check"))?,
    )?);
    let entries = files
        .iter()
        .map(|(path, mode, bytes)| (path.as_str(), *mode, bytes.clone()))
        .collect::<Vec<_>>();
    let initrd = work.join("initramfs.cpio");
    fs::write(&initrd, initramfs(&entries)?)?;
    let drive = config_drive(&work, "nri", CONFIG, None)?;
    let console = work.join("console.log");
    fs::write(&console, b"")?;
    let mut command = vm::isolated_boot_command(&DirectBoot {
        arch: Arch::X86_64,
        kernel: Some(&built_kernel(&target)?),
        initrd: Some(&initrd),
        disk: Some(&drive),
        config_drive: None,
        firmware: None,
        append: "rdinit=/tmpfs-root quiet nok.test=nri",
        memory_mb: 2048,
        serial_log: Some(console.clone()),
        forward: None,
        ipv4_only: false,
        reboot: false,
    });
    eprintln!("+ {}", util::render(&command));
    let mut child = command.spawn().context("start the NRI guest")?;
    let begun = Instant::now();
    let result = loop {
        let log = read_lossy(&console);
        if crate::test_vm::FORBIDDEN
            .iter()
            .any(|bad| log.contains(bad))
            || log.contains("nri-check: FAILED")
        {
            break Err(anyhow::anyhow!("guest reported a failure"));
        }
        if log.contains("nri-check: all passed") {
            break Ok(());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Err(anyhow::anyhow!("guest exited: {status}")),
            Err(error) => break Err(error.into()),
            Ok(None) if begun.elapsed() >= Duration::from_secs(150) => {
                break Err(anyhow::anyhow!("NRI guest timed out"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    let log = read_lossy(&console);
    for line in log.lines().filter(|line| line.contains("nri-check:")) {
        println!("{line}");
    }
    if let Err(error) = result {
        eprintln!("{log}");
        bail!("{error}; console: {}", console.display());
    }
    Ok(())
}

fn build_guest(work: &Path) -> Result<PathBuf> {
    let scratch = work.join(format!("go-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&scratch)?;
    for archive in [util::fetch(&SOURCE)?, util::fetch(&crate::kubelet::GO)?] {
        let mut tar = Command::new("tar");
        tar.arg("-xzf").arg(archive).arg("-C").arg(&scratch);
        util::run(tar)?;
    }
    let binary = work.join("nri-check");
    let mut go = Command::new(scratch.join("go/bin/go"));
    go.current_dir(scratch.join("cri-tools-1.37.0"))
        .args(["build", "-trimpath", "-buildvcs=false", "-o"])
        .arg(&binary)
        .arg(util::workspace_root().join("tests/nri/check.go"))
        .env_remove("GOROOT")
        .env("GOENV", "off")
        .env("GOTOOLCHAIN", "local")
        .env("GOFLAGS", "-mod=vendor")
        .env("GOPROXY", "off")
        .env("GOSUMDB", "off")
        .env("GOTELEMETRY", "off")
        .env("CGO_ENABLED", "0")
        .env("GOOS", "linux")
        .env("GOARCH", "amd64")
        .env("GOCACHE", work.join("gocache"))
        .env("GOPATH", scratch.join("gopath"));
    util::run(go)?;
    ensure!(
        crate::cni::is_static_elf(&fs::read(&binary)?)?,
        "NRI guest oracle must be static"
    );
    Ok(binary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_config_enables_only_the_fixture_plugins() {
        let config = nok_config::parse(CONFIG.as_bytes()).unwrap();
        let nri = config.nri.unwrap();
        assert_eq!(nri.plugins()["00"].name, "nokos-gate");
        assert!(nri.plugins()["00"].required);
        assert_eq!(nri.plugins()["10"].name, "nokos-observer");
        assert!(!nri.plugins()["10"].required);
        assert!(config.cluster.is_none());
        assert!(config.registries.is_some());
    }
}
