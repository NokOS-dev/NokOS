//! `cargo xtask test vm`: boot test for nok-init as PID 1.
//!
//! Packs the static nok-init binary as `/init` in an initramfs, boots a pinned
//! Ubuntu kernel in QEMU and checks the serial console for nok-init's startup
//! messages. Until NokOS has its own kernel (WBS 1.1) this uses the distro kernel
//! workaround from docs/plan.md §10.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::util::{self, Pinned};
use crate::vm::{self, Arch, DirectBoot};

/// Ubuntu 26.04 cloud image kernel (generic flavour), pinned by date and hash.
pub const UBUNTU_KERNEL: Pinned = Pinned {
    url: "https://cloud-images.ubuntu.com/resolute/20261108/unpacked/resolute-server-cloudimg-amd64-vmlinuz-generic",
    sha256: "646f7e41faa4b7c8899deee5f725c39eb46987977b5d0ab4340deb3463d9de86",
    file: "resolute-20261108-amd64-vmlinuz-generic",
};

/// Messages nok-init prints on startup, in order.
const EXPECTED: &[&str] = &[
    "started as pid 1",
    "logging to /dev/kmsg",
    "early mounts: 9 ok, 0 failed",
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

    let work = util::target_dir().join("xtask").join("test-vm");
    fs::create_dir_all(&work)?;
    let initrd = work.join("initramfs.cpio");
    let log = work.join("console.log");
    let _ = fs::remove_file(&log);

    let binary = fs::read(&init).with_context(|| format!("read {}", init.display()))?;
    fs::write(&initrd, initramfs(&binary)?)?;

    let kernel = match kernel {
        Some(k) => k,
        None => util::fetch(&UBUNTU_KERNEL)?,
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

/// Builds an uncompressed newc cpio archive with `/dev/console` and `/init`.
///
/// `/dev/console` must exist in the initramfs: the kernel opens it to give
/// init its stdin/stdout/stderr, and devtmpfs is not mounted yet.
pub fn initramfs(init: &[u8]) -> Result<Vec<u8>> {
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
    fn missing_reports_the_first_absent_message() {
        assert_eq!(missing(""), Some(EXPECTED[0]));
        assert_eq!(missing(EXPECTED[0]), Some(EXPECTED[1]));
        assert_eq!(missing(&EXPECTED.join("\n")), None);
    }

    #[test]
    fn initramfs_has_newc_entries_and_alignment() {
        let archive = initramfs(b"#!fake").unwrap();
        assert!(archive.starts_with(b"070701"));
        assert_eq!(archive.len() % 4, 0);
        let text = String::from_utf8_lossy(&archive);
        for name in ["dev\0", "dev/console\0", "init\0", "TRAILER!!!\0"] {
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
