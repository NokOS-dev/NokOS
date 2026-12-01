//! `cargo xtask`: build, image and VM automation for NokOS.
//!
//! Every build step is reachable from here so CI and developers run the same
//! commands (docs/plan.md §8).

mod test_vm;
mod util;
mod vm;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::util::{env_or, render, run, target_dir, workspace_root};
use crate::vm::{Arch, DirectBoot};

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
    /// Run VM-level tests.
    Test {
        #[command(subcommand)]
        what: TestCmd,
    },
    /// Manage the pinned builder container.
    Builder {
        #[command(subcommand)]
        action: BuilderAction,
    },
    /// Test cluster (control plane VM + workers). Not implemented yet (WBS 0.7).
    Cluster {
        #[arg(value_parser = ["up", "down", "status"])]
        action: String,
    },
}

#[derive(Debug, Subcommand)]
enum TestCmd {
    /// Boot nok-init as PID 1 under a pinned Ubuntu kernel and check the console.
    Vm {
        /// Use this kernel instead of the pinned Ubuntu kernel.
        #[arg(long)]
        kernel: Option<PathBuf>,
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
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
            let cmd = vm::direct_boot_command(&DirectBoot {
                arch,
                kernel: &kernel,
                initrd: initrd.as_deref(),
                disk: disk.as_deref(),
                append: &append,
                memory_mb,
                serial_log: None,
            });
            if dry_run {
                println!("{}", render(&cmd));
                Ok(())
            } else {
                run(cmd)
            }
        }
        Cmd::Test {
            what: TestCmd::Vm {
                kernel,
                timeout_secs,
            },
        } => test_vm::run(kernel, Duration::from_secs(timeout_secs)),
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
            // Pass /dev/kvm through when the host has it (VM tests in the builder).
            if vm::kvm_available() {
                cmd.args(["--device", "/dev/kvm"]);
            }
            // Separate target dir so Linux artifacts don't clobber the host's.
            cmd.arg("-v")
                .arg(format!("{}:/src", root.display()))
                .args(["-e", "CARGO_TARGET_DIR=/src/target/builder"])
                .args(["-e", "NOK_CACHE_DIR=/src/target/builder/cache"])
                .args(["-w", "/src", BUILDER_IMAGE])
                .args(args);
            run(cmd)
        }
        Cmd::Cluster { action } => {
            anyhow::bail!("`cargo xtask cluster {action}` is not implemented yet (WBS 0.7)")
        }
    }
}

pub(crate) fn build(arch: Arch, debug: bool) -> Result<()> {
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
    let out = target_dir().join(target).join(profile);
    for bin in IMAGE_BINARIES {
        println!("{}", out.join(bin).display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
