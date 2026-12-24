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
    /// Name as `uname -m` prints it.
    pub fn name(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    pub fn musl_target(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64-unknown-linux-musl",
            Arch::Aarch64 => "aarch64-unknown-linux-musl",
        }
    }
}

/// Options for a VM: a kernel booted directly by QEMU, or a disk booted by
/// UEFI firmware.
#[derive(Debug)]
pub struct DirectBoot<'a> {
    pub arch: Arch,
    /// Booted by QEMU itself; `None` leaves booting to the firmware.
    pub kernel: Option<&'a Path>,
    /// UEFI firmware; QEMU's default BIOS when `None`.
    pub firmware: Option<Firmware<'a>>,
    pub initrd: Option<&'a Path>,
    pub disk: Option<&'a Path>,
    /// A second disk, raw, such as a configuration drive. Never booted.
    pub config_drive: Option<&'a Path>,
    pub append: &'a str,
    pub memory_mb: u32,
    /// Write the serial console to this file instead of stdio.
    pub serial_log: Option<PathBuf>,
    pub forward: Option<Forward<'a>>,
    /// Disable IPv6 router advertisements from QEMU user networking.
    pub ipv4_only: bool,
    /// Restart the VM when the guest reboots, instead of exiting QEMU.
    pub reboot: bool,
}

/// OVMF as two flash devices (x86_64 only).
#[derive(Debug, Clone, Copy)]
pub struct Firmware<'a> {
    /// Firmware code, read-only.
    pub code: &'a Path,
    /// Writable copy of the variable store, owned by this VM.
    pub vars: &'a Path,
}

/// Makes a TCP port of the VM reachable on 127.0.0.1 of this machine only.
#[derive(Debug, Clone, Copy)]
pub struct Forward<'a> {
    pub host_port: u16,
    /// Address and port in the VM.
    pub guest: &'a str,
}

impl Forward<'static> {
    /// The management API of nokd (port 50443) at the address the VM gets by
    /// DHCP from QEMU.
    pub fn api(host_port: u16) -> Self {
        Self {
            host_port,
            guest: ":50443",
        }
    }
}

pub fn kvm_available() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

pub fn direct_boot_command(opts: &DirectBoot<'_>) -> Command {
    direct_boot(opts, true)
}

pub fn isolated_boot_command(opts: &DirectBoot<'_>) -> Command {
    direct_boot(opts, false)
}

fn direct_boot(opts: &DirectBoot<'_>, network: bool) -> Command {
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
    if let Some(firmware) = opts.firmware {
        cmd.arg("-drive").arg(format!(
            "if=pflash,format=raw,unit=0,readonly=on,file={}",
            firmware.code.display()
        ));
        cmd.arg("-drive").arg(format!(
            "if=pflash,format=raw,unit=1,file={}",
            firmware.vars.display()
        ));
    }
    if let Some(kernel) = opts.kernel {
        cmd.arg("-kernel").arg(kernel);
        if let Some(initrd) = opts.initrd {
            cmd.arg("-initrd").arg(initrd);
        }
    }
    if let Some(disk) = opts.disk {
        // A raw image must be named raw: if QEMU guesses, it refuses writes
        // to sector 0.
        let format = match disk.extension().and_then(|e| e.to_str()) {
            Some("qcow2") => "qcow2",
            _ => "raw",
        };
        let file = format!("format={format},file={}", disk.display());
        if opts.firmware.is_some() {
            // The firmware boots the disk first instead of trying the network.
            cmd.arg("-drive")
                .arg(format!("if=none,id=disk0,{file}"))
                .args(["-device", "virtio-blk-pci,drive=disk0,bootindex=0"]);
        } else {
            cmd.arg("-drive").arg(format!("if=virtio,{file}"));
        }
    }
    if let Some(drive) = opts.config_drive {
        cmd.arg("-drive")
            .arg(format!("if=virtio,format=raw,file={}", drive.display()));
    }
    if network {
        let forward = opts.forward.map_or_else(String::new, |f| {
            format!(",hostfwd=tcp:127.0.0.1:{}-{}", f.host_port, f.guest)
        });
        let ipv6 = if opts.ipv4_only { ",ipv6=off" } else { "" };
        cmd.args([
            "-netdev",
            &format!("user,id=n0{ipv6}{forward}"),
            "-device",
            "virtio-net-pci,netdev=n0",
        ]);
    } else {
        cmd.args(["-nic", "none"]);
    }
    cmd.args(["-device", "virtio-rng-pci"]);
    // Without -kernel the kernel takes its built-in command line (ADR-015).
    if opts.kernel.is_some() {
        let cmdline = format!("console={console} panic=-1 {}", opts.append);
        cmd.args(["-append", cmdline.trim()]);
    }
    if !opts.reboot {
        cmd.arg("-no-reboot");
    }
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
            kernel: Some(Path::new("bzImage")),
            firmware: None,
            initrd: None,
            disk: None,
            config_drive: None,
            append: "quiet",
            memory_mb: 1024,
            serial_log: None,
            forward: None,
            ipv4_only: false,
            reboot: false,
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
            kernel: Some(Path::new("k")),
            firmware: None,
            initrd: Some(Path::new("i")),
            disk: None,
            config_drive: None,
            append: "",
            memory_mb: 512,
            serial_log: Some(PathBuf::from("/tmp/console.log")),
            forward: Some(Forward {
                host_port: 1234,
                guest: "10.0.2.15:50443",
            }),
            ipv4_only: false,
            reboot: true,
        };
        let line = render(&direct_boot_command(&opts));
        assert!(line.contains("user,id=n0,hostfwd=tcp:127.0.0.1:1234-10.0.2.15:50443 "));
        assert!(line.contains("-serial file:/tmp/console.log"));
        assert!(!line.contains("-nographic"));
        assert!(line.contains("-initrd i"));
        assert!(!line.contains("-no-reboot"));
    }

    #[test]
    fn disks_name_their_format() {
        let mut opts = DirectBoot {
            arch: Arch::X86_64,
            kernel: Some(Path::new("k")),
            firmware: None,
            initrd: None,
            disk: Some(Path::new("state.img")),
            config_drive: None,
            append: "",
            memory_mb: 512,
            serial_log: None,
            forward: None,
            ipv4_only: false,
            reboot: false,
        };
        let line = render(&direct_boot_command(&opts));
        assert!(line.contains("-drive if=virtio,format=raw,file=state.img"));
        assert!(line.ends_with("-no-reboot"));
        opts.disk = Some(Path::new("node.qcow2"));
        let line = render(&direct_boot_command(&opts));
        assert!(line.contains("format=qcow2,file=node.qcow2"));
    }

    #[test]
    fn firmware_boots_the_disk_without_kernel_arguments() {
        let opts = DirectBoot {
            arch: Arch::X86_64,
            kernel: None,
            firmware: Some(Firmware {
                code: Path::new("CODE.fd"),
                vars: Path::new("vars.fd"),
            }),
            initrd: Some(Path::new("ignored")),
            disk: Some(Path::new("nokos.qcow2")),
            config_drive: None,
            append: "ignored",
            memory_mb: 512,
            serial_log: None,
            forward: None,
            ipv4_only: false,
            reboot: false,
        };
        let line = render(&direct_boot_command(&opts));
        assert!(line.contains("-drive if=pflash,format=raw,unit=0,readonly=on,file=CODE.fd"));
        assert!(line.contains("-drive if=pflash,format=raw,unit=1,file=vars.fd"));
        assert!(line.contains("-drive if=none,id=disk0,format=qcow2,file=nokos.qcow2"));
        assert!(line.contains("-device virtio-blk-pci,drive=disk0,bootindex=0"));
        for absent in ["-kernel", "-initrd", "-append", "if=virtio"] {
            assert!(!line.contains(absent), "{absent}: {line}");
        }
    }

    #[test]
    fn a_config_drive_is_a_second_disk_that_is_not_booted() {
        let opts = DirectBoot {
            arch: Arch::X86_64,
            kernel: None,
            firmware: Some(Firmware {
                code: Path::new("CODE.fd"),
                vars: Path::new("vars.fd"),
            }),
            initrd: None,
            disk: Some(Path::new("nokos.qcow2")),
            config_drive: Some(Path::new("drive.img")),
            append: "",
            memory_mb: 512,
            serial_log: None,
            forward: None,
            ipv4_only: false,
            reboot: true,
        };
        let line = render(&direct_boot_command(&opts));
        assert!(line.contains("-device virtio-blk-pci,drive=disk0,bootindex=0"));
        assert!(line.contains("-drive if=virtio,format=raw,file=drive.img"));
        assert_eq!(line.matches("bootindex").count(), 1);
    }

    #[test]
    fn the_api_is_opened_on_this_machine_only() {
        let opts = DirectBoot {
            arch: Arch::X86_64,
            kernel: Some(Path::new("k")),
            firmware: None,
            initrd: None,
            disk: None,
            config_drive: None,
            append: "",
            memory_mb: 512,
            serial_log: None,
            forward: Some(Forward::api(50999)),
            ipv4_only: false,
            reboot: false,
        };
        let line = render(&direct_boot_command(&opts));
        assert!(
            line.contains("-netdev user,id=n0,hostfwd=tcp:127.0.0.1:50999-:50443 "),
            "{line}"
        );
    }
}
