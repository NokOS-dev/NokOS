//! `cargo xtask`: build, image and VM automation for NokOS.
//!
//! Every build step is reachable from here so CI and developers run the same
//! commands (docs/plan.md §8).

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

/// Binaries that end up in the OS image.
const IMAGE_BINARIES: &[&str] = &["nok-init", "nokd", "nokctl"];
const BUILDER_IMAGE: &str = "nokos-builder:dev";

#[derive(Debug, Parser)]
#[command(name = "cargo xtask", about = "NokOS build automation")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Build the OS binaries as static musl executables.
    Build {
        #[arg(long, value_enum, default_value_t = Arch::X86_64)]
        arch: Arch,
        /// Build without optimizations.
        #[arg(long)]
        debug: bool,
    },
    /// Boot a kernel (and optional initramfs or disk) in QEMU with a serial console.
    Vm {
        #[arg(long, value_enum, default_value_t = Arch::X86_64)]
        arch: Arch,
        /// Kernel image (bzImage / Image). Required until `xtask disk` exists.
        #[arg(long)]
        kernel: PathBuf,
        #[arg(long)]
        initrd: Option<PathBuf>,
        /// Raw or qcow2 disk image attached as virtio-blk.
        #[arg(long)]
        disk: Option<PathBuf>,
        /// Extra kernel command line arguments.
        #[arg(long, default_value = "")]
        append: String,
        #[arg(long, default_value_t = 2048)]
        memory_mb: u32,
        /// Print the QEMU command instead of running it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Manage the pinned builder container.
    Builder {
        #[command(subcommand)]
        action: BuilderAction,
    },
    /// Test cluster (control plane VM + NokOS workers). Not implemented yet.
    Cluster {
        #[arg(value_parser = ["up", "down", "status"])]
        action: String,
    },
}

#[derive(Debug, Subcommand)]
enum BuilderAction {
    /// Build the builder image from builder/Dockerfile.
    Image,
    /// Run a command inside the builder with the repository mounted at /src.
    Run {
        #[arg(trailing_var_arg = true, required = true)]
        cmd: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    fn musl_target(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64-unknown-linux-musl",
            Arch::Aarch64 => "aarch64-unknown-linux-musl",
        }
    }
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Cmd::Build { arch, debug } => build(arch, debug),
        Cmd::Vm {
            arch,
            kernel,
            initrd,
            disk,
            append,
            memory_mb,
            dry_run,
        } => {
            let cmd = qemu_command(
                arch,
                &kernel,
                initrd.as_deref(),
                disk.as_deref(),
                &append,
                memory_mb,
            );
            if dry_run {
                println!("{}", render(&cmd));
                Ok(())
            } else {
                run(cmd)
            }
        }
        Cmd::Builder {
            action: BuilderAction::Image,
        } => {
            let root = workspace_root();
            let mut cmd = Command::new("docker");
            cmd.args(["build", "-t", BUILDER_IMAGE, "-f"])
                .arg(root.join("builder/Dockerfile"))
                .arg(&root);
            run(cmd)
        }
        Cmd::Builder {
            action: BuilderAction::Run { cmd: args },
        } => {
            let root = workspace_root();
            let mut cmd = Command::new("docker");
            cmd.args(["run", "--rm"]);
            if std::io::stdin().is_terminal() {
                cmd.arg("-it");
            }
            // Separate target dir so Linux artifacts don't clobber the host's.
            cmd.arg("-v")
                .arg(format!("{}:/src", root.display()))
                .args(["-e", "CARGO_TARGET_DIR=/src/target/builder"])
                .args(["-w", "/src", BUILDER_IMAGE])
                .args(args);
            run(cmd)
        }
        Cmd::Cluster { action } => bail!(
            "`cargo xtask cluster {action}` is not implemented yet (WBS 0.7). \
             It needs a Linux host with KVM; see docs/development.md"
        ),
    }
}

fn build(arch: Arch, debug: bool) -> Result<()> {
    let target = arch.musl_target();
    let mut cmd = Command::new(env_or("CARGO", "cargo"));
    cmd.current_dir(workspace_root())
        .args(["build", "--target", target]);
    if !debug {
        cmd.arg("--release");
    }
    for bin in IMAGE_BINARIES {
        cmd.args(["--package", bin]);
    }
    run(cmd)?;
    let profile = if debug { "debug" } else { "release" };
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"));
    let out = target_dir.join(target).join(profile);
    for bin in IMAGE_BINARIES {
        println!("{}", out.join(bin).display());
    }
    Ok(())
}

fn qemu_command(
    arch: Arch,
    kernel: &Path,
    initrd: Option<&Path>,
    disk: Option<&Path>,
    append: &str,
    memory_mb: u32,
) -> Command {
    let kvm = Path::new("/dev/kvm").exists();
    let (binary, machine, console) = match arch {
        Arch::X86_64 => ("qemu-system-x86_64", "q35", "ttyS0"),
        Arch::Aarch64 => ("qemu-system-aarch64", "virt", "ttyAMA0"),
    };
    let mut cmd = Command::new(binary);
    cmd.args([
        "-machine",
        machine,
        "-m",
        &memory_mb.to_string(),
        "-smp",
        "2",
        "-nographic",
    ]);
    if kvm {
        cmd.args(["-accel", "kvm", "-cpu", "host"]);
    } else {
        cmd.args(["-accel", "tcg", "-cpu", "max"]);
    }
    cmd.arg("-kernel").arg(kernel);
    if let Some(initrd) = initrd {
        cmd.arg("-initrd").arg(initrd);
    }
    if let Some(disk) = disk {
        cmd.arg("-drive")
            .arg(format!("if=virtio,file={}", disk.display()));
    }
    cmd.args([
        "-netdev",
        "user,id=n0",
        "-device",
        "virtio-net-pci,netdev=n0",
    ]);
    cmd.args(["-device", "virtio-rng-pci"]);
    let cmdline = format!("console={console} panic=-1 {append}");
    cmd.args(["-append", cmdline.trim(), "-no-reboot"]);
    cmd
}

fn run(mut cmd: Command) -> Result<()> {
    eprintln!("+ {}", render(&cmd));
    let status = cmd
        .status()
        .with_context(|| format!("failed to start {:?}", cmd.get_program()))?;
    if !status.success() {
        bail!("command failed with {status}");
    }
    Ok(())
}

fn render(cmd: &Command) -> String {
    std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn qemu_command_includes_kernel_and_console() {
        let cmd = qemu_command(
            Arch::X86_64,
            Path::new("bzImage"),
            None,
            None,
            "quiet",
            1024,
        );
        let line = render(&cmd);
        assert!(line.starts_with("qemu-system-x86_64 "));
        assert!(line.contains("-kernel bzImage"));
        assert!(line.contains("console=ttyS0 panic=-1 quiet"));
    }
}
