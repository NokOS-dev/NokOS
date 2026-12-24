//! Full upstream CRI validation against nokd in one NokOS test VM (WBS 3.14).

mod ginkgo;
mod host_tools;
mod images;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::util::{self, Pinned};
use crate::vm::{self, Arch, DirectBoot};
use crate::{cni, e2fsprogs, test_apparmor, test_images, test_ntp, test_registry, test_vm};

const CRITEST: Pinned = Pinned {
    url: "https://github.com/kubernetes-sigs/cri-tools/releases/download/v1.37.0/critest-v1.37.0-linux-amd64.tar.gz",
    sha256: "e39780b83deac72e3d70599a6641f4db7661b63ebe15aa6d9f6d46dde06a4c05",
    file: "critest-v1.37.0-linux-amd64.tar.gz",
};

pub fn run(timeout: Duration) -> Result<()> {
    util::require_kvm("cargo xtask test critest")?;
    let work = util::target_dir().join("xtask/test-critest");
    fs::create_dir_all(&work)?;
    for name in [
        "console.log",
        "results.json",
        "summary.json",
        "environment-error.txt",
        "test.img",
    ] {
        if let Err(error) = fs::remove_file(work.join(name))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
    }
    let result = run_vm(&work, timeout);
    // Extract whatever the guest has finished even after an interrupted run.
    let drive = work.join("test.img");
    if drive.is_file() {
        let mut copy = Command::new("mcopy");
        copy.arg("-i")
            .arg(&drive)
            .arg("::results.json")
            .arg(work.join("results.json"));
        if let Err(error) = util::run(copy) {
            eprintln!("critest: results unavailable: {error}");
        }
    }
    let summary = summarize(&work);
    if let Err(error) = &result {
        fs::write(work.join("environment-error.txt"), format!("{error:#}\n"))?;
    }
    result?;
    summary
}

pub fn inventory() -> Result<()> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "the pinned critest inventory requires Linux x86_64"
    );
    prepare_inventory(&util::target_dir().join("xtask/test-critest-inventory"))
}

fn prepare_inventory(work: &Path) -> Result<()> {
    for name in [
        "release-inventory.json",
        "inventory.json",
        "nri-build-info.txt",
    ] {
        if let Err(error) = fs::remove_file(work.join(name))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
    }
    let release = work.join("release");
    fs::create_dir_all(&release)?;
    let archive = util::fetch(&CRITEST)?;
    let mut tar = Command::new("tar");
    tar.arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(&release)
        .arg("critest");
    util::run(tar)?;
    // Preserve the official inventory even if the guest binary cannot be built.
    let release_inventory = work.join("release-inventory.json");
    dry_run(&release.join("critest"), &release_inventory)?;
    ginkgo::build(work)?;
    let inventory = work.join("inventory.json");
    dry_run(&work.join("critest"), &inventory)?;
    verify_inventory(&release_inventory, &inventory)?;
    println!("critest inventories match: 142 registered, 137 selected");
    Ok(())
}

fn run_vm(work: &Path, timeout: Duration) -> Result<()> {
    prepare_inventory(work)?;
    let cache = util::cache_dir()?.join("test-images");
    let mut images = test_images::prepare_pinned(&cache, "registry.k8s.io", images::KUBERNETES)?;
    images.extend(test_images::prepare_pinned(
        &cache,
        "gcr.io",
        images::CRI_TOOLS,
    )?);
    let registry = test_registry::start_cached(&images)?;
    let ntp = test_ntp::start()?;
    let mut config = format!(
        "version: 1\nnetwork:\n  ipv4:\n    address: 10.0.2.15/24\n    dns: [127.0.0.1]\ntime:\n  servers: [\"10.0.2.2:{ntp}\"]\nregistries:\n  mirrors:\n    registry.k8s.io: [\"http://10.0.2.2:{registry}\"]\n    k8s.gcr.io: [\"http://10.0.2.2:{registry}\"]\n    gcr.io: [\"http://10.0.2.2:{registry}\"]\n  insecure: [\"10.0.2.2:{registry}\"]\n"
    );
    // The Serial specs register and tear down the Stubs themselves. Outside
    // their lifetime the full suite must still be able to admit workloads.
    config.push_str(
        "nri:\n  plugins:\n    - {name: critest-00, index: '00'}\n    - {name: critest-10, index: '10'}\n",
    );
    let config_drive = test_vm::config_drive(work, "critest", &config, None)?;
    let drive = work.join("test.img");
    let mut mkfs = Command::new("mkfs.fat");
    mkfs.args(["-C", "-n", "NOKTEST"]).arg(&drive).arg("131072");
    util::run(mkfs)?;
    let mut copy = Command::new("mcopy");
    copy.arg("-i")
        .arg(&drive)
        .arg(work.join("critest"))
        .arg(work.join("ginkgo"))
        .arg("::/");
    util::run(copy)?;

    let state = work.join("state.img");
    test_vm::state_disk_with_size(&state, 4096)?;
    let initrd = initramfs(work)?;
    let kernel = test_vm::built_kernel(&util::target_dir())?;
    let log = work.join("console.log");
    let append = format!("rdinit=/tmpfs-root quiet audit=1 nok.test=critest nok.test.ntp={ntp}");
    let mut cmd = vm::direct_boot_command(&DirectBoot {
        arch: Arch::X86_64,
        kernel: Some(&kernel),
        firmware: None,
        initrd: Some(&initrd),
        disk: Some(&state),
        config_drive: Some(&config_drive),
        append: &append,
        memory_mb: 3072,
        serial_log: Some(log.clone()),
        forward: None,
        ipv4_only: true,
        reboot: false,
    });
    // The third disk is only for the test service. nokd reads NOKCONFIG
    // read-only on a different device, even while reports are being written.
    cmd.arg("-drive")
        .arg(format!("if=virtio,format=raw,file={}", drive.display()));
    cmd.stdin(Stdio::null());
    eprintln!("+ {}", util::render(&cmd));
    let mut child = cmd.spawn().context("start critest VM")?;
    let start = Instant::now();
    let outcome = loop {
        let console = test_vm::read_lossy(&log);
        if console.contains("critest-test: complete exit=") {
            break Ok(());
        }
        if let Some(error) = console
            .lines()
            .find_map(|line| line.strip_prefix("critest-test: environment failure: "))
        {
            break Err(anyhow::anyhow!("guest test environment failed: {error}"));
        }
        match child.try_wait() {
            Ok(None) if !console.contains("Kernel panic") => {}
            Ok(_) => break Err(anyhow::anyhow!("critest VM stopped unexpectedly")),
            Err(error) => break Err(error.into()),
        }
        if start.elapsed() > timeout {
            break Err(anyhow::anyhow!("critest VM timed out after {timeout:?}"));
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    let _ = child.kill();
    child.wait()?;
    let console = test_vm::read_lossy(&log);
    for line in console
        .lines()
        .rev()
        .take(60)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        println!("{line}");
    }
    println!(
        "critest console: {} ({:.1}s)",
        log.display(),
        start.elapsed().as_secs_f64()
    );
    outcome
}

fn dry_run(binary: &Path, report: &Path) -> Result<()> {
    let mut command = Command::new(binary);
    command
        .args(["--ginkgo.dry-run", "--ginkgo.no-color"])
        .arg(format!("--ginkgo.json-report={}", report.display()))
        .stdout(Stdio::null());
    util::run(command)
}

fn verify_inventory(release: &Path, guest: &Path) -> Result<()> {
    let mut jq = Command::new("jq");
    jq.args(["-ne", "--slurpfile", "release"])
        .arg(release)
        .arg("--slurpfile")
        .arg("guest")
        .arg(guest)
        .arg(
            r#"
            def specs: [.SpecReports[] | select(.LeafNodeType == "It") |
                [.ContainerHierarchyTexts, .ContainerHierarchyLabels, .LeafNodeText,
                 .LeafNodeLabels, (.LeafNodeLocation.FileName | split("/") | last),
                 .LeafNodeLocation.LineNumber, .State]] | sort;
            ($release[0][0] | specs) as $official |
            ($guest[0][0] | specs) as $rebuilt |
            ($official | length) == 142 and
            ($official | map(select(.[-1] == "passed")) | length) == 137 and
            $official == $rebuilt
            "#,
        );
    util::run(jq).context("guest critest inventory differs from the pinned release or G2 scope")
}

fn initramfs(work: &Path) -> Result<PathBuf> {
    crate::build(Arch::X86_64, false)?;
    let mut cargo = Command::new(util::env_or("CARGO", "cargo"));
    cargo.current_dir(util::workspace_root()).args([
        "build",
        "--release",
        "--package",
        "nok-init",
        "--example",
        "supervised",
        "--example",
        "tmpfs-root",
        "--package",
        "nok-cri",
        "--example",
        "cri-apparmor-check",
        "--target",
        Arch::X86_64.musl_target(),
    ]);
    util::run(cargo)?;
    let release = util::target_dir()
        .join(Arch::X86_64.musl_target())
        .join("release");
    let read = |name: &str| fs::read(release.join(name)).with_context(|| format!("read {name}"));
    let apparmor = read("examples/cri-apparmor-check")?;
    let mut files = vec![
        ("init", 0o755, read("nok-init")?),
        ("tmpfs-root", 0o755, read("examples/tmpfs-root")?),
        ("usr/bin/nokd", 0o755, read("examples/supervised")?),
        ("usr/bin/nokd-real", 0o755, read("nokd")?),
        ("usr/bin/cri-apparmor-check", 0o755, apparmor.clone()),
        ("usr/libexec/nok-test/apparmor/sudo", 0o755, apparmor),
        ("usr/bin/nok-state", 0o755, read("nok-state")?),
        ("usr/bin/mount", 0o755, read("nok-mount")?),
        ("usr/bin/umount", 0o755, read("nok-mount")?),
    ];
    let tools: Vec<_> = e2fsprogs::programs("x86_64")?
        .into_iter()
        .map(|(name, data)| (format!("usr/sbin/{name}"), data))
        .collect();
    let plugins: Vec<_> = cni::files("x86_64")?
        .into_iter()
        .filter(|(name, _)| *name != cni::LICENSE)
        .map(|(name, data)| (format!("usr/libexec/cni/{name}"), data))
        .collect();
    let host_tools = host_tools::files(work)?;
    files.extend(
        tools
            .iter()
            .chain(&plugins)
            .chain(&host_tools)
            .map(|(name, data)| (name.as_str(), 0o755, data.clone())),
    );
    let apparmor_tools = test_apparmor::files(work)?;
    files.extend(
        apparmor_tools
            .iter()
            .map(|(path, mode, data)| (path.as_str(), *mode, data.clone())),
    );
    let initrd = work.join("initramfs.cpio");
    fs::write(&initrd, test_vm::initramfs(&files)?)?;
    Ok(initrd)
}

fn summarize(work: &Path) -> Result<()> {
    let inventory = work.join("inventory.json");
    let actual = work.join("results.json");
    ensure!(
        inventory.is_file(),
        "critest inventory unavailable: environment failure, denominator unknown"
    );
    // jq is installed by scripts/provision-ci-host.sh. The inventory includes
    // every registered It; actual states only count for the scheduled specs.
    let empty = work.join("empty.json");
    fs::write(&empty, "[]")?;
    let mut jq = Command::new("jq");
    jq.args(["-n", "--slurpfile", "inventory"])
        .arg(inventory)
        .arg("--slurpfile")
        .arg("actual")
        .arg(if actual.is_file() { &actual } else { &empty })
        .arg(include_str!("test_critest/summary.jq"));
    let summary = util::output(jq)?;
    fs::write(work.join("summary.json"), &summary)?;
    println!("{summary}");
    ensure!(
        actual.is_file(),
        "critest results unavailable: environment failure"
    );
    let mut jq = Command::new("jq");
    jq.args(["-r", r#"
        .nonpassing[] |
        select((.name | contains("AppArmor")) and
            (.reason | test("load profiles:|find sudo binary:|open temp file:|AppArmor is disabled on this host"))) |
        "\(.name): \(.reason)"
    "#])
    .arg(work.join("summary.json"));
    let setup_errors = util::output(jq)?;
    if !setup_errors.is_empty() {
        fs::write(work.join("environment-error.txt"), &setup_errors)?;
        bail!("AppArmor setup failed during critest (see environment-error.txt)");
    }
    let mut jq = Command::new("jq");
    jq.args(["-e", ".complete and .goal_met"])
        .arg(work.join("summary.json"));
    if util::run(jq).is_err() {
        bail!("critest validation incomplete or below the 95% goal (see summary.json)");
    }
    Ok(())
}
