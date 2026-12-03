//! QEMU command construction.

use std::path::{Path, PathBuf};
use std::process::Command;

use clap::ValueEnum;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    pub fn musl_target(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64-unknown-linux-musl",
            Arch::Aarch64 => "aarch64-unknown-linux-musl",
        }
    }
}

/// Options for booting a kernel directly (no firmware, no disk bootloader).
#[derive(Debug)]
pub struct DirectBoot<'a> {
    pub arch: Arch,
    pub kernel: &'a Path,
    pub initrd: Option<&'a Path>,
    pub disk: Option<&'a Path>,
    pub append: &'a str,
    pub memory_mb: u32,
    /// Write the serial console to this file instead of stdio.
    pub serial_log: Option<PathBuf>,
    pub forward: Option<Forward<'a>>,
}

/// Makes a TCP port of the VM reachable on 127.0.0.1 of this machine only.
#[derive(Debug, Clone, Copy)]
pub struct Forward<'a> {
    pub host_port: u16,
    /// Address and port in the VM.
    pub guest: &'a str,
}

pub fn kvm_available() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

pub fn direct_boot_command(opts: &DirectBoot<'_>) -> Command {
    let (binary, machine, console) = match opts.arch {
        Arch::X86_64 => ("qemu-system-x86_64", "q35", "ttyS0"),
        Arch::Aarch64 => ("qemu-system-aarch64", "virt", "ttyAMA0"),
    };
    let mut cmd = Command::new(binary);
    cmd.args([
        "-machine",
        machine,
        "-m",
        &opts.memory_mb.to_string(),
        "-smp",
        "2",
    ]);
    if kvm_available() {
        cmd.args(["-accel", "kvm", "-cpu", "host"]);
    } else {
        cmd.args(["-accel", "tcg", "-cpu", "max"]);
    }
    match &opts.serial_log {
        Some(log) => {
            cmd.args(["-display", "none", "-monitor", "none", "-serial"])
                .arg(format!("file:{}", log.display()));
        }
        None => {
            cmd.arg("-nographic");
        }
    }
    cmd.arg("-kernel").arg(opts.kernel);
    if let Some(initrd) = opts.initrd {
        cmd.arg("-initrd").arg(initrd);
    }
    if let Some(disk) = opts.disk {
        cmd.arg("-drive")
            .arg(format!("if=virtio,file={}", disk.display()));
    }
    let forward = opts.forward.map_or_else(String::new, |f| {
        format!(",hostfwd=tcp:127.0.0.1:{}-{}", f.host_port, f.guest)
    });
    cmd.args([
        "-netdev",
        &format!("user,id=n0{forward}"),
        "-device",
        "virtio-net-pci,netdev=n0",
    ]);
    cmd.args(["-device", "virtio-rng-pci"]);
    let cmdline = format!("console={console} panic=-1 {}", opts.append);
    cmd.args(["-append", cmdline.trim(), "-no-reboot"]);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::render;

    #[test]
    fn direct_boot_includes_kernel_and_console() {
        let opts = DirectBoot {
            arch: Arch::X86_64,
            kernel: Path::new("bzImage"),
            initrd: None,
            disk: None,
            append: "quiet",
            memory_mb: 1024,
            serial_log: None,
            forward: None,
        };
        let line = render(&direct_boot_command(&opts));
        assert!(!line.contains("hostfwd"));
        assert!(line.starts_with("qemu-system-x86_64 "));
        assert!(line.contains("-kernel bzImage"));
        assert!(line.contains("-nographic"));
        assert!(line.contains("console=ttyS0 panic=-1 quiet"));
    }

    #[test]
    fn serial_log_replaces_nographic() {
        let opts = DirectBoot {
            arch: Arch::X86_64,
            kernel: Path::new("k"),
            initrd: Some(Path::new("i")),
            disk: None,
            append: "",
            memory_mb: 512,
            serial_log: Some(PathBuf::from("/tmp/console.log")),
            forward: Some(Forward {
                host_port: 1234,
                guest: "10.0.2.15:50443",
            }),
        };
        let line = render(&direct_boot_command(&opts));
        assert!(line.contains("user,id=n0,hostfwd=tcp:127.0.0.1:1234-10.0.2.15:50443 "));
        assert!(line.contains("-serial file:/tmp/console.log"));
        assert!(!line.contains("-nographic"));
        assert!(line.contains("-initrd i"));
    }
}
