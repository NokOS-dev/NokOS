//! `cargo xtask`: build, image and VM automation for NokOS.
//!
//! Every build step is reachable from here so CI and developers run the same
//! commands (docs/plan.md §8).

mod boot_loop;
mod cc;
mod cluster;
mod cni;
mod disk;
mod e2fsprogs;
mod fuzz;
mod kernel;
mod kubelet;
mod ovmf;
mod proto;
mod rootfs;
mod test_apparmor;
mod test_apps;
mod test_cri;
#[cfg(target_os = "linux")]
mod test_cri_fake;
#[cfg(target_os = "linux")]
mod test_cri_streaming;
mod test_critest;
mod test_ctr;
mod test_images;
mod test_net;
mod test_nri;
mod test_ntp;
#[path = "../../crates/nokd/src/test_pki.rs"]
mod test_pki;
mod test_registry;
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

/// Binaries built by `cargo xtask build`: the OS binaries
/// ([`rootfs::BINARIES`]) and nokctl.
const IMAGE_BINARIES: &[&str] = &["nok-init", "nok-state", "nokd", "nokctl"];
const BUILDER_IMAGE: &str = "nokos-builder:dev";
/// The builder with the fuzzing toolchain (WBS 2.7).
const FUZZ_IMAGE: &str = "nokos-builder:fuzz";

/// Dockerfile stage and image tag.
fn builder_image(fuzz: bool) -> (&'static str, &'static str) {
    if fuzz {
        ("fuzz", FUZZ_IMAGE)
    } else {
        ("builder", BUILDER_IMAGE)
    }
}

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
    /// Build the pinned kernel from the config fragments in kernel/.
    Kernel {
        #[arg(long, value_enum, default_value = "virt-x86_64")]
        profile: kernel::Profile,
        /// Generate and check the .config without building.
        #[arg(long)]
        config_only: bool,
    },
    /// Build the read-only root filesystem (erofs) of the disk image in
    /// target/image/<arch> (run it in the builder).
    Rootfs {
        #[arg(long, value_enum, default_value_t = Arch::X86_64)]
        arch: Arch,
    },
    /// Assemble the GPT disk image from the root filesystem and the kernel in
    /// target/image/<arch>, with the GPL sources next to it (run it in the
    /// builder).
    Disk {
        #[arg(long, value_enum, default_value_t = Arch::X86_64)]
        arch: Arch,
        /// Also write a qcow2 copy.
        #[arg(long)]
        qcow2: bool,
        /// Build everything a second time and fail unless the bytes match.
        #[arg(long)]
        check: bool,
    },
    /// Copy the e2fsprogs programs built in the builder image to
    /// target/e2fsprogs (run it in the builder).
    E2fsprogs,
    /// Download the pinned CNI plugins (cached, SHA-256 checked) and keep the
    /// ones of the root filesystem in target/cni (run it outside the builder,
    /// where the download cache lasts).
    Cni {
        #[arg(long, value_enum, default_value_t = Arch::X86_64)]
        arch: Arch,
    },
    /// Build the pinned kubelet from source without cgo (cached, SHA-256
    /// checked) into target/kubelet (on the server only: Linux x86_64,
    /// outside the builder, where the cache lasts).
    Kubelet {
        #[arg(long, value_enum, default_value_t = Arch::X86_64)]
        arch: Arch,
        /// Also download the official build and print its size.
        #[arg(long)]
        compare: bool,
    },
    /// Copy the pinned UEFI firmware of the builder image to target/ovmf
    /// (run it in the builder).
    Ovmf,
    /// Generate the management API and CRI code from their proto files
    /// (needs protoc).
    Proto {
        /// Only check that the committed code is up to date.
        #[arg(long)]
        check: bool,
    },
    /// Boot a kernel (and optional initramfs or disk), or a disk image with
    /// UEFI firmware, in QEMU with a serial console.
    Vm {
        #[arg(long, value_enum, default_value_t = Arch::X86_64)]
        arch: Arch,
        /// Kernel image (bzImage / Image) booted by QEMU. Without it, UEFI
        /// firmware (`cargo xtask ovmf`) boots the disk.
        #[arg(long, required_unless_present = "disk")]
        kernel: Option<PathBuf>,
        #[arg(long)]
        initrd: Option<PathBuf>,
        /// Raw or qcow2 disk image attached as virtio-blk.
        #[arg(long)]
        disk: Option<PathBuf>,
        /// Configuration drive: a raw FAT image labelled NOKCONFIG with
        /// config.yaml and pki/, attached as a second disk.
        #[arg(long)]
        config_drive: Option<PathBuf>,
        /// Make the management API of the VM reachable on 127.0.0.1:<PORT>
        /// of this machine, for nokctl --node 127.0.0.1:<PORT>.
        #[arg(long)]
        api_port: Option<u16>,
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
    /// Local Kubernetes test cluster on QEMU/KVM (control plane + workers).
    Cluster {
        #[command(subcommand)]
        action: cluster::ClusterCmd,
    },
    /// Fuzz the parsers of outside input (run it in the fuzzing image:
    /// `cargo xtask builder run --fuzz cargo xtask fuzz ...`).
    Fuzz {
        #[command(subcommand)]
        action: fuzz::FuzzCmd,
    },
}

#[derive(Debug, Subcommand)]
enum TestCmd {
    /// Boot nok-init as PID 1 under the NokOS kernel and check the console.
    Vm {
        /// Use this kernel instead of the last one built by `cargo xtask kernel`.
        #[arg(long)]
        kernel: Option<PathBuf>,
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
    },
    /// Boot the disk image again and again with UEFI firmware, each round
    /// ended by a power cut, and report the boot stage times (needs the disk
    /// image, OVMF and e2fsprogs).
    BootLoop {
        /// Rounds on the disk as built.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
        /// Rounds after the disk grows by 64 MiB once; 0 skips growing.
        #[arg(long, default_value_t = 5)]
        grown_rounds: u32,
        /// For one round; a round that grows the disk gets twice as long.
        #[arg(long, default_value_t = 60)]
        timeout_secs: u64,
        /// Keep the firmware variables from round to round instead of giving
        /// every round new ones (OVMF then stalls in rounds 64 and 65).
        #[arg(long)]
        keep_vars: bool,
    },
    /// Serve the CRI socket of nok-cri and check it with the pinned crictl
    /// (Linux x86_64 or aarch64, no VM).
    Cri,
    /// Run the full upstream CRI validation suite in a dedicated NokOS VM (KVM).
    Critest {
        #[arg(long, default_value_t = 3300)]
        timeout_secs: u64,
        /// Compare the pinned Linux x86_64 test inventories without starting a VM.
        #[arg(long)]
        inventory_only: bool,
    },
    /// Check the enabled NRI socket and lifecycle inside an isolated KVM guest.
    Nri,
}

#[derive(Debug, Subcommand)]
enum BuilderAction {
    /// Build the builder image from builder/Dockerfile.
    Image {
        /// Build the fuzzing image instead: the builder plus the nightly of
        /// fuzz/rust-toolchain.toml and cargo-fuzz.
        #[arg(long)]
        fuzz: bool,
    },
    /// Run a command inside the builder with the repository mounted at /src.
    Run {
        /// Run it in the fuzzing image.
        #[arg(long)]
        fuzz: bool,
        #[arg(trailing_var_arg = true, required = true)]
        cmd: Vec<String>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Cmd::Build { arch, debug } => build(arch, debug),
        Cmd::Kernel {
            profile,
            config_only,
        } => kernel::run(profile, config_only),
        Cmd::Rootfs { arch } => rootfs::run(arch),
        Cmd::Disk { arch, qcow2, check } => disk::run(arch, qcow2, check),
        Cmd::E2fsprogs => e2fsprogs::copy(),
        Cmd::Cni { arch } => cni::run(arch),
        Cmd::Kubelet { arch, compare } => kubelet::run(arch, compare),
        Cmd::Ovmf => ovmf::copy(),
        Cmd::Proto { check } => proto::run(check),
        Cmd::Vm {
            arch,
            kernel,
            initrd,
            disk,
            config_drive,
            api_port,
            append,
            memory_mb,
            dry_run,
        } => {
            // Firmware for a disk boot; the variable store is per VM.
            let vars = target_dir().join("xtask").join("vm-vars.fd");
            let firmware = match kernel {
                Some(_) => None,
                None => {
                    if !matches!(arch, Arch::X86_64) {
                        anyhow::bail!("UEFI disk boot is x86_64 only (ADR-015)");
                    }
                    let (code, template) = ovmf::files()?;
                    std::fs::create_dir_all(vars.parent().unwrap_or(&vars))?;
                    std::fs::copy(template, &vars)?;
                    Some(code)
                }
            };
            let cmd = vm::direct_boot_command(&DirectBoot {
                arch,
                kernel: kernel.as_deref(),
                firmware: firmware
                    .as_deref()
                    .map(|code| vm::Firmware { code, vars: &vars }),
                initrd: initrd.as_deref(),
                disk: disk.as_deref(),
                config_drive: config_drive.as_deref(),
                append: &append,
                memory_mb,
                serial_log: None,
                forward: api_port.map(vm::Forward::api),
                ipv4_only: false,
                reboot: false,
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
        Cmd::Test {
            what:
                TestCmd::BootLoop {
                    count,
                    grown_rounds,
                    timeout_secs,
                    keep_vars,
                },
        } => boot_loop::run(boot_loop::Options {
            count,
            grown_rounds,
            timeout: Duration::from_secs(timeout_secs),
            keep_vars,
        }),
        Cmd::Test { what: TestCmd::Cri } => test_cri::run(),
        Cmd::Test {
            what:
                TestCmd::Critest {
                    inventory_only: true,
                    ..
                },
        } => test_critest::inventory(),
        Cmd::Test {
            what: TestCmd::Critest { timeout_secs, .. },
        } => test_critest::run(Duration::from_secs(timeout_secs)),
        Cmd::Test { what: TestCmd::Nri } => test_nri::run(),
        Cmd::Builder {
            action: BuilderAction::Image { fuzz },
        } => {
            let root = workspace_root();
            let (stage, image) = builder_image(fuzz);
            let mut cmd = Command::new("docker");
            cmd.args(["build", "--target", stage, "-t", image, "-f"])
                .arg(root.join("builder/Dockerfile"))
                .arg(&root);
            run(cmd)
        }
        Cmd::Builder {
            action: BuilderAction::Run { fuzz, cmd: args },
        } => builder_run(builder_image(fuzz).1, args),
        Cmd::Cluster { action } => cluster::run(action),
        Cmd::Fuzz { action } => fuzz::run_cmd(action),
    }
}

/// Host identity and devices used to start the builder container.
#[derive(Debug)]
struct BuilderUser {
    uid: u32,
    gid: u32,
    /// Group owning /dev/kvm, when the host has KVM.
    kvm_gid: Option<u32>,
}

/// Runs `args` in the builder as the invoking host user, so files written to
/// the bind-mounted workspace stay owned by that user (a root-owned
/// `target/builder/` breaks the next CI job's checkout).
fn builder_run(image: &str, args: Vec<String>) -> Result<()> {
    let root = workspace_root();
    let id = |flag: &str| -> Result<u32> {
        let mut cmd = Command::new("id");
        cmd.arg(flag);
        Ok(util::output(cmd)?.trim().parse()?)
    };
    let user = BuilderUser {
        uid: id("-u")?,
        gid: id("-g")?,
        kvm_gid: vm::kvm_available()
            .then(|| std::fs::metadata("/dev/kvm").ok())
            .flatten()
            .map(|m| std::os::unix::fs::MetadataExt::gid(&m)),
    };
    // Create the writable directories on the host first. If Docker or the
    // container created them, they could end up owned by another user.
    for dir in ["home", "cargo-home", "cache"] {
        std::fs::create_dir_all(root.join("target/builder").join(dir))?;
    }
    run(builder_run_command(
        &root,
        &user,
        std::io::stdin().is_terminal(),
        image,
        &args,
    ))
}

fn builder_run_command(
    root: &std::path::Path,
    user: &BuilderUser,
    tty: bool,
    image: &str,
    args: &[String],
) -> Command {
    let mut cmd = Command::new("docker");
    cmd.args(["run", "--rm"]);
    if tty {
        cmd.arg("-it");
    }
    cmd.args(["--user", &format!("{}:{}", user.uid, user.gid)]);
    // Pass /dev/kvm through (VM tests in the builder). The device keeps its
    // host group, so the container user must join that group to open it.
    if let Some(gid) = user.kvm_gid {
        cmd.args(["--device", "/dev/kvm", "--group-add", &gid.to_string()]);
    }
    // The host UID usually has no passwd entry in the image, so HOME would be
    // "/" (not writable). Point HOME and CARGO_HOME into the workspace; the
    // crate cache then also survives between runs. Toolchains stay in the
    // image's RUSTUP_HOME and binaries in /usr/local/cargo/bin (on PATH).
    // A separate target dir keeps Linux artifacts away from the host's.
    cmd.arg("-v")
        .arg(format!("{}:/src", root.display()))
        .args(["-e", "HOME=/src/target/builder/home"])
        .args(["-e", "CARGO_HOME=/src/target/builder/cargo-home"])
        .args(["-e", "CARGO_TARGET_DIR=/src/target/builder"])
        .args(["-e", "NOK_CACHE_DIR=/src/target/builder/cache"])
        .args(["-w", "/src", image])
        .args(args);
    cmd
}

pub(crate) fn build(arch: Arch, debug: bool) -> Result<()> {
    let target = arch.musl_target();
    let mut cmd = Command::new(env_or("CARGO", "cargo"));
    cmd.current_dir(workspace_root())
        .args(["build", "--target", target]);
    cc::configure(&mut cmd, arch)?;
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

    #[test]
    fn builder_runs_as_host_user_with_writable_home() {
        let user = BuilderUser {
            uid: 1001,
            gid: 1002,
            kvm_gid: Some(993),
        };
        let line = render(&builder_run_command(
            std::path::Path::new("/w"),
            &user,
            false,
            BUILDER_IMAGE,
            &["cargo".into(), "test".into()],
        ));
        assert!(line.contains("--user 1001:1002"), "{line}");
        assert!(line.contains("--device /dev/kvm --group-add 993"), "{line}");
        assert!(line.contains("-e HOME=/src/target/builder/home"), "{line}");
        assert!(
            line.contains("-e CARGO_HOME=/src/target/builder/cargo-home"),
            "{line}"
        );
        assert!(!line.contains("-it"), "{line}");
        assert!(line.ends_with("nokos-builder:dev cargo test"), "{line}");
    }

    #[test]
    fn builder_without_kvm_has_no_device() {
        let user = BuilderUser {
            uid: 501,
            gid: 20,
            kvm_gid: None,
        };
        let line = render(&builder_run_command(
            std::path::Path::new("/w"),
            &user,
            true,
            FUZZ_IMAGE,
            &[],
        ));
        assert!(line.contains("--user 501:20 "), "{line}");
        assert!(!line.contains("/dev/kvm"), "{line}");
        assert!(line.contains("-it"), "{line}");
        assert!(line.ends_with("nokos-builder:fuzz"), "{line}");
    }

    #[test]
    fn plain_and_fuzz_images_are_separate_stages() {
        assert_eq!(builder_image(false), ("builder", BUILDER_IMAGE));
        assert_eq!(builder_image(true), ("fuzz", FUZZ_IMAGE));
    }
}
