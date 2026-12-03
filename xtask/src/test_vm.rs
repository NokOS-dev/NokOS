//! `cargo xtask test vm`: boot test for nok-init as PID 1.
//!
//! Packs the static nok-init binary as `/init` in an initramfs, boots the
//! NokOS kernel (`cargo xtask kernel`) in QEMU and checks the serial console for
//! nok-init's startup messages. The `supervised` example of nok-init takes the
//! place of nokd and fails on purpose to test supervision.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::kernel::Profile;
use crate::util;
use crate::vm::{self, Arch, DirectBoot};

/// Messages nok-init prints on startup, in order.
const EXPECTED: &[&str] = &[
    "started as pid 1",
    "logging to /dev/kmsg",
    "early mounts: 9 ok, 0 failed",
    "nokd exited with code 3, restarting in 200 ms",
    "nokd was killed by signal 6, restarting in 400 ms",
    "supervised: run 3, 0 zombies",
];

/// How long nok-init must keep running after the last message.
const SETTLE: Duration = Duration::from_secs(1);

pub fn run(kernel: Option<PathBuf>, timeout: Duration) -> Result<()> {
    if !vm::kvm_available() {
        eprintln!("warning: /dev/kvm not available, using TCG emulation (slow)");
    }
    crate::build(Arch::X86_64, false)?;
    let init = util::target_dir()
        .join(Arch::X86_64.musl_target())
        .join("release")
        .join("nok-init");

    let mut cargo = Command::new(util::env_or("CARGO", "cargo"));
    cargo.current_dir(util::workspace_root()).args([
        "build",
        "--release",
        "--package",
        "nok-init",
        "--example",
        "supervised",
        "--target",
        Arch::X86_64.musl_target(),
    ]);
    util::run(cargo)?;
    let service = init.with_file_name("examples").join("supervised");

    let work = util::target_dir().join("xtask").join("test-vm");
    fs::create_dir_all(&work)?;
    let initrd = work.join("initramfs.cpio");
    let log = work.join("console.log");
    let _ = fs::remove_file(&log);

    let binary = fs::read(&init).with_context(|| format!("read {}", init.display()))?;
    let nokd = fs::read(&service).with_context(|| format!("read {}", service.display()))?;
    fs::write(&initrd, initramfs(&binary, &nokd)?)?;

    let kernel = match kernel {
        Some(k) => k,
        None => built_kernel(&util::target_dir())?,
    };

    let mut cmd = vm::direct_boot_command(&DirectBoot {
        arch: Arch::X86_64,
        kernel: &kernel,
        initrd: Some(&initrd),
        disk: None,
        // `quiet` keeps informational kernel messages from interleaving with
        // nok-init's line on the shared console (seen on nokos-ci with KVM).
        // Warnings and panics are still printed.
        append: "rdinit=/init quiet",
        memory_mb: 512,
        serial_log: Some(log.clone()),
    });
    eprintln!("+ {}", util::render(&cmd));
    let mut child = cmd.spawn().context("failed to start QEMU")?;

    // If PID 1 exits, the kernel panics (panic=-1 reboots) and -no-reboot makes
    // QEMU exit, so QEMU ending by itself is a failure.
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        let started = missing(&console(&log)).is_none();
        if started || start.elapsed() > timeout {
            if started {
                std::thread::sleep(SETTLE);
            }
            let exited = child.try_wait()?;
            let _ = child.kill();
            let _ = child.wait();
            break exited;
        }
        std::thread::sleep(Duration::from_millis(200));
    };

    let console = console(&log);
    let missing = missing(&console);
    if missing.is_none() && status.is_none() {
        println!(
            "PASS: {} messages, pid 1 still running ({:.1}s)",
            EXPECTED.len(),
            start.elapsed().as_secs_f64()
        );
        println!("console log: {}", log.display());
        return Ok(());
    }
    eprintln!("---- console (last 40 lines) ----");
    let lines: Vec<&str> = console.lines().collect();
    for l in &lines[lines.len().saturating_sub(40)..] {
        eprintln!("{l}");
    }
    match (status, missing) {
        (Some(s), Some(m)) => bail!("QEMU exited ({s}) without the message {m:?}"),
        (Some(s), None) => bail!("QEMU exited ({s}) after startup: pid 1 did not keep running"),
        (None, m) => bail!("timed out after {timeout:?} waiting for {m:?}"),
    }
}

/// Most recently built NokOS kernel: built directly, or in the builder
/// container, which has its own target directory.
fn built_kernel(target: &Path) -> Result<PathBuf> {
    [target.to_path_buf(), target.join("builder")]
        .iter()
        .map(|dir| Profile::VirtX86_64.built_image(dir))
        .filter_map(|image| Some((fs::metadata(&image).ok()?.modified().ok()?, image)))
        .max()
        .map(|(_, image)| image)
        .context(
            "no NokOS kernel found. Build it with \
             `cargo xtask builder run cargo xtask kernel`, or pass --kernel",
        )
}

/// Console output so far; tolerates bytes that are not UTF-8.
fn console(log: &Path) -> String {
    fs::read(log)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// First expected message that is not on the console.
fn missing(console: &str) -> Option<&'static str> {
    EXPECTED.iter().copied().find(|m| !console.contains(m))
}

/// Builds an uncompressed newc cpio archive with `/dev/console`, `/init` and
/// `/usr/bin/nokd`.
///
/// `/dev/console` must exist in the initramfs: the kernel opens it to give
/// init its stdin/stdout/stderr, and devtmpfs is not mounted yet.
pub fn initramfs(init: &[u8], nokd: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut ino = 1;
    let mut entry = |name: &str, mode: u32, rdev: (u32, u32), data: &[u8]| -> Result<()> {
        let namesize = name.len() + 1;
        let filesize = u32::try_from(data.len()).context("file too large for cpio")?;
        let header = format!(
            "070701{ino:08x}{mode:08x}{:08x}{:08x}{:08x}{:08x}{filesize:08x}{:08x}{:08x}{:08x}{:08x}{namesize:08x}{:08x}",
            0, 0, 1, 0, 0, 0, rdev.0, rdev.1, 0
        );
        ino += 1;
        out.write_all(header.as_bytes())?;
        out.write_all(name.as_bytes())?;
        out.push(0);
        pad4(&mut out);
        out.write_all(data)?;
        pad4(&mut out);
        Ok(())
    };
    entry("dev", 0o040755, (0, 0), &[])?;
    entry("dev/console", 0o020600, (5, 1), &[])?;
    entry("init", 0o100755, (0, 0), init)?;
    entry("usr", 0o040755, (0, 0), &[])?;
    entry("usr/bin", 0o040755, (0, 0), &[])?;
    entry("usr/bin/nokd", 0o100755, (0, 0), nokd)?;
    entry("TRAILER!!!", 0, (0, 0), &[])?;
    Ok(out)
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_kernel_picks_the_newest_image() {
        let dir = std::env::temp_dir().join(format!("xtask-kernel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(built_kernel(&dir).is_err());

        let host = Profile::VirtX86_64.built_image(&dir);
        let builder = Profile::VirtX86_64.built_image(&dir.join("builder"));
        for (image, secs) in [(&host, 2), (&builder, 1)] {
            fs::create_dir_all(image.parent().unwrap()).unwrap();
            let time = std::time::UNIX_EPOCH + Duration::from_secs(secs);
            fs::File::create(image).unwrap().set_modified(time).unwrap();
        }
        assert_eq!(built_kernel(&dir).unwrap(), host);
        fs::remove_file(&host).unwrap();
        assert_eq!(built_kernel(&dir).unwrap(), builder);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_reports_the_first_absent_message() {
        assert_eq!(missing(""), Some(EXPECTED[0]));
        assert_eq!(missing(EXPECTED[0]), Some(EXPECTED[1]));
        assert_eq!(missing(&EXPECTED.join("\n")), None);
    }

    #[test]
    fn initramfs_has_newc_entries_and_alignment() {
        let archive = initramfs(b"#!fake", b"#!service").unwrap();
        assert!(archive.starts_with(b"070701"));
        assert_eq!(archive.len() % 4, 0);
        let text = String::from_utf8_lossy(&archive);
        for name in [
            "dev\0",
            "dev/console\0",
            "init\0",
            "usr/bin/nokd\0",
            "TRAILER!!!\0",
        ] {
            assert!(text.contains(name), "missing {name:?}");
        }
        // dev/console is a character device 5:1.
        let pos = text.find("dev/console").unwrap();
        let header = &text[pos - 110..pos];
        assert_eq!(&header[14..22], "00002180"); // mode 020600
        assert_eq!(&header[78..86], "00000005"); // rdevmajor
        assert_eq!(&header[86..94], "00000001"); // rdevminor
    }
}
