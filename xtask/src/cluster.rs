//! `cargo xtask cluster`: local Kubernetes test cluster on QEMU/KVM (WBS 0.7,
//! 3.10).
//!
//! Layout (sized for the 10 GB `nokos-ci` host):
//!
//! | node     | role          | OS     | memory  | cluster IP  | SSH (host)     |
//! |----------|---------------|--------|---------|-------------|----------------|
//! | nok-cp   | control plane | Ubuntu | 3072 MB | 10.77.0.10  | 127.0.0.1:2220 |
//! | nok-w1   | worker        | NokOS  | 2048 MB | 10.77.0.11  | none           |
//!
//! A QEMU multicast socket network links the VMs on 10.77.0.0/24 without root
//! or host bridge setup. Ubuntu nodes also have QEMU user networking (NAT,
//! internet, SSH/API port forwards) and are bootstrapped by cloud-init with
//! kubeadm. flannel is the CNI on every node, and kube-proxy runs in nftables
//! mode.
//!
//! NokOS workers (the default, #94 decision 6) boot the disk image of
//! `cargo xtask disk` with UEFI firmware and join through the `cluster:`
//! section of their machine configuration (ADR-021): the CA that xtask makes
//! for kubeadm, the bootstrap token and the API address. nok-net sets up one
//! network card, so a NokOS worker has only the cluster card and reaches the
//! internet through the control plane, which masquerades for it; it starts
//! once the control plane is set up. It has no SSH: its serial console holds
//! the logs of nok-init, nokd and kubelet. `--worker-os ubuntu` gives Ubuntu
//! workers instead, for comparison.

mod cadvisor;

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};

use crate::util::{self, Pinned};
use crate::vm::Arch;
use crate::{disk, kernel, ovmf, rootfs, test_vm};

/// The version of kubelet in the NokOS root filesystem (ADR-019).
const K8S_VERSION: &str = "1.37.4";
const K8S_MINOR: &str = "v1.37";
const K8S_PKG: &str = "1.37.4-1.1";
const AGNHOST_VERSION: &str = "2.67.0";

const UBUNTU_IMAGE: Pinned = Pinned {
    url: "https://cloud-images.ubuntu.com/resolute/20261108/resolute-server-cloudimg-amd64.img",
    sha256: "7b90593f5532b49b7e3fe3d2743f0d1f0d822e5b07cebcd8e00c0df8069ecab9",
    file: "resolute-20261108-server-cloudimg-amd64.img",
};

const SUBNET: &str = "10.77.0";
const FIRST_IP: u8 = 10;
const MCAST: &str = "230.0.0.1:12077";
const SSH_BASE_PORT: u16 = 2220;
const API_HOST_PORT: u16 = 16443;
const DISK_SIZE: &str = "20G";
/// The overlay on the NokOS image; the STATE partition grows into it on the
/// first boot (ADR-014) and holds the images kubelet pulls.
const NOKOS_DISK_SIZE: &str = "10G";
/// The DNS server of QEMU user networking, which a NokOS worker reaches
/// through the control plane.
const NAT_DNS: &str = "10.0.2.3";
/// The tenth address of the service subnet in kubeadm-init.yaml.
const CLUSTER_DNS: &str = "10.96.0.10";
/// Memory left for the host OS, runner and Docker builds.
const HOST_RESERVE_MB: u64 = 2048;
const MAX_WORKERS: u8 = 4;
/// Where Ubuntu nodes leave the result of node-setup.sh.
const SETUP_STATE: &str = "/var/lib/nok-cluster";
/// The serial console of a NokOS worker repeats kubelet's log, so `logs`
/// prints this many times more of it.
const NOKOS_LOG_FACTOR: usize = 4;

const NODE_SETUP: &str = include_str!("../../tests/cluster/node-setup.sh");
const KUBEADM_INIT: &str = include_str!("../../tests/cluster/kubeadm-init.yaml");
const KUBEADM_JOIN: &str = include_str!("../../tests/cluster/kubeadm-join.yaml");
const NETWORK_CONFIG: &str = include_str!("../../tests/cluster/network-config.yaml");
/// flannel v0.28.11, changed for the cluster (see the file's header).
const FLANNEL: &str = include_str!("../../tests/cluster/flannel.yaml");
const SMOKE: &str = include_str!("../../tests/cluster/smoke.yaml");

#[derive(Debug, Subcommand)]
pub enum ClusterCmd {
    /// Build the test-only NokOS disk that enables kubelet CRI metrics (in the builder).
    CadvisorImage,
    /// Create and start the cluster, then wait until every node is Ready.
    Up {
        /// Number of worker VMs.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=MAX_WORKERS as i64))]
        workers: u8,
        /// What the workers run.
        #[arg(long, value_enum, default_value_t = Os::Nokos)]
        worker_os: Os,
        #[arg(long, default_value_t = 3072)]
        cp_memory_mb: u32,
        #[arg(long, default_value_t = 2048)]
        worker_memory_mb: u32,
        #[arg(long, default_value_t = 2)]
        cpus: u8,
        /// Give up waiting for Ready nodes after this many minutes.
        #[arg(long, default_value_t = 30)]
        timeout_min: u64,
        /// Only write VM disks and configuration files; do not start VMs.
        #[arg(long)]
        render_only: bool,
        /// Boot the separate kubelet CRI metrics test image on NokOS workers.
        #[arg(long)]
        cadvisor_metrics: bool,
    },
    /// Show VM processes and `kubectl get nodes`.
    Status,
    /// Deploy a test workload and check Service DNS and Pod networking.
    Smoke {
        #[arg(long, default_value_t = 10)]
        timeout_min: u64,
        /// Also validate the smoke Pod's CRI metrics on the test-image kubelet.
        #[arg(long)]
        cadvisor_metrics: bool,
    },
    /// Print serial console tails and node setup logs (for CI failures).
    Logs {
        #[arg(long, default_value_t = 60)]
        lines: usize,
    },
    /// Open SSH to an Ubuntu node, or run a command on it.
    Ssh {
        /// Node name (nok-cp, nok-w1, ...).
        node: String,
        #[arg(trailing_var_arg = true)]
        cmd: Vec<String>,
    },
    /// Stop all VMs and delete per-cluster state (the image cache is kept).
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    ControlPlane,
    Worker,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::ControlPlane => "control-plane",
            Role::Worker => "worker",
        }
    }
}

/// What a node runs. The control plane is always Ubuntu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Os {
    /// The NokOS disk image of `cargo xtask disk` (WBS 3.10).
    Nokos,
    /// Ubuntu with kubeadm and containerd, for comparison.
    Ubuntu,
}

impl Os {
    fn as_str(self) -> &'static str {
        match self {
            Os::Nokos => "nokos",
            Os::Ubuntu => "ubuntu",
        }
    }
}

#[derive(Debug, Clone)]
struct Node {
    name: String,
    role: Role,
    os: Os,
    index: u8,
    memory_mb: u32,
}

impl Node {
    fn ip(&self) -> String {
        format!("{SUBNET}.{}", FIRST_IP + self.index)
    }
    fn ssh_port(&self) -> u16 {
        SSH_BASE_PORT + u16::from(self.index)
    }
    fn nat_mac(&self) -> String {
        format!("52:54:00:12:00:{:02x}", self.index)
    }
    fn cluster_mac(&self) -> String {
        format!("52:54:00:77:00:{:02x}", self.index)
    }
}

fn layout(workers: u8, worker_os: Os, cp_memory_mb: u32, worker_memory_mb: u32) -> Vec<Node> {
    let mut nodes = vec![Node {
        name: "nok-cp".into(),
        role: Role::ControlPlane,
        os: Os::Ubuntu,
        index: 0,
        memory_mb: cp_memory_mb,
    }];
    nodes.extend((1..=workers).map(|i| Node {
        name: format!("nok-w{i}"),
        role: Role::Worker,
        os: worker_os,
        index: i,
        memory_mb: worker_memory_mb,
    }));
    nodes
}

fn state_dir() -> PathBuf {
    util::target_dir().join("cluster")
}

pub fn run(cmd: ClusterCmd) -> Result<()> {
    match cmd {
        ClusterCmd::CadvisorImage => cadvisor_image(),
        ClusterCmd::Up {
            workers,
            worker_os,
            cp_memory_mb,
            worker_memory_mb,
            cpus,
            timeout_min,
            render_only,
            cadvisor_metrics,
        } => up(
            &layout(workers, worker_os, cp_memory_mb, worker_memory_mb),
            cpus,
            Duration::from_secs(timeout_min * 60),
            render_only,
            cadvisor_metrics,
        ),
        ClusterCmd::Status => status(),
        ClusterCmd::Smoke {
            timeout_min,
            cadvisor_metrics,
        } => smoke(Duration::from_secs(timeout_min * 60), cadvisor_metrics),
        ClusterCmd::Logs { lines } => logs(lines),
        ClusterCmd::Ssh { node, cmd } => {
            let node = saved_nodes()?
                .into_iter()
                .find(|n| n.name == node)
                .with_context(|| format!("no node named {node}"))?;
            if node.os == Os::Nokos {
                bail!(
                    "{} runs NokOS, which has no SSH; its logs are in {}",
                    node.name,
                    state_dir().join(&node.name).join("console.log").display()
                );
            }
            let mut ssh = ssh_command(&node);
            if !cmd.is_empty() {
                ssh.arg("--").args(cmd);
            }
            util::run(ssh)
        }
        ClusterCmd::Down => down(),
    }
}

/// What NokOS workers boot from, built by `cargo xtask disk` and
/// `cargo xtask ovmf`.
struct NokosFiles {
    image: PathBuf,
    firmware_code: PathBuf,
    firmware_vars: PathBuf,
}

impl NokosFiles {
    fn find(cadvisor_metrics: bool) -> Result<Self> {
        let (out, command) = if cadvisor_metrics {
            (cadvisor_image_dir(), "cluster cadvisor-image")
        } else {
            (rootfs::dir(Arch::X86_64), "disk")
        };
        let image = std::path::absolute(out.join(disk::IMAGE))?;
        if !image.is_file() {
            bail!(
                "{} not found; build it with cargo xtask builder run cargo xtask {command}",
                image.display()
            );
        }
        let (firmware_code, firmware_vars) = ovmf::files()?;
        Ok(Self {
            image,
            firmware_code,
            firmware_vars,
        })
    }
}

fn cadvisor_image_dir() -> PathBuf {
    rootfs::dir(Arch::X86_64).join("test-cadvisor")
}

fn cadvisor_image() -> Result<()> {
    let arch = Arch::X86_64;
    rootfs::check_arch(arch)?;
    let out = cadvisor_image_dir();
    fs::create_dir_all(&out)?;
    let launcher = out.join("kubelet-launcher");
    let mut rustc = Command::new("rustc");
    rustc
        .args(["--edition", "2024", "--target", arch.musl_target()])
        .args([
            "-C",
            "linker=rust-lld",
            "-C",
            "opt-level=s",
            "-C",
            "strip=symbols",
        ])
        .arg(util::workspace_root().join("xtask/src/cluster/cadvisor_kubelet.rs"))
        .arg("-o")
        .arg(&launcher);
    util::run(rustc)?;
    rootfs::make_with_kubelet_launcher(arch, &out, Some(&launcher))?;
    let kernel = kernel::Profile::VirtX86_64.built_image(&std::path::absolute(util::target_dir())?);
    disk::assemble(&out, &kernel)?;
    println!(
        "cluster cAdvisor test image: {}",
        out.join(disk::IMAGE).display()
    );
    Ok(())
}

fn up(
    nodes: &[Node],
    cpus: u8,
    timeout: Duration,
    render_only: bool,
    cadvisor_metrics: bool,
) -> Result<()> {
    let start = Instant::now();
    let state = state_dir();
    let has_nokos = nodes.iter().any(|n| n.os == Os::Nokos);
    if cadvisor_metrics && !has_nokos {
        bail!("the cAdvisor metrics test image requires a NokOS worker");
    }
    let mut nokos_files = None;
    if !render_only {
        util::require_kvm("cargo xtask cluster up")?;
        let mut bins = vec![
            "qemu-system-x86_64",
            "qemu-img",
            "cloud-localds",
            "ssh",
            "ssh-keygen",
            "openssl",
        ];
        if has_nokos {
            bins.extend(["mkfs.fat", "mcopy"]);
        }
        for bin in bins {
            if !util::which(bin) {
                bail!("{bin} not found (run scripts/provision-ci-host.sh on the host)");
            }
        }
        if running_nodes()?.next().is_some() {
            bail!("cluster is already running; run `cargo xtask cluster down` first");
        }
        check_memory(nodes)?;
        if has_nokos {
            nokos_files = Some(NokosFiles::find(cadvisor_metrics)?);
        }
    }
    if state.exists() {
        fs::remove_dir_all(&state)?;
    }
    fs::create_dir_all(&state)?;

    // Render-only runs (template checks) skip the ~600 MB image download.
    let base = if render_only {
        PathBuf::new()
    } else {
        util::fetch(&UBUNTU_IMAGE)?
    };
    let key = state.join("id_ed25519");
    let mut keygen = Command::new("ssh-keygen");
    keygen
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "nok-cluster", "-f"])
        .arg(&key);
    util::run(keygen)?;
    let pubkey = fs::read_to_string(key.with_extension("pub"))?;

    let (ca_crt, ca_key, ca_hash) = generate_ca(&state)?;
    let token = format!("{}.{}", util::random_alnum(6)?, util::random_alnum(16)?);
    let cp_ip = nodes[0].ip();

    let mut index = String::new();
    for node in nodes {
        let dir = state.join(&node.name);
        fs::create_dir_all(&dir)?;
        match node.os {
            Os::Ubuntu => {
                let user_data = user_data(
                    node,
                    pubkey.trim(),
                    &cp_ip,
                    &token,
                    &ca_hash,
                    &ca_crt,
                    &ca_key,
                )?;
                fs::write(dir.join("user-data"), user_data)?;
                let network = util::render_template(
                    NETWORK_CONFIG,
                    &[
                        ("NAT_MAC", &node.nat_mac()),
                        ("CLUSTER_MAC", &node.cluster_mac()),
                        ("NODE_IP", &node.ip()),
                    ],
                )?;
                fs::write(dir.join("network-config"), network)?;
                if !render_only {
                    ubuntu_disks(&dir, &base)?;
                }
            }
            Os::Nokos => {
                let config = machine_config(node, &cp_ip, &token, &ca_crt);
                fs::write(dir.join("config.yaml"), &config)?;
                if let Some(files) = &nokos_files {
                    nokos_disks(&dir, &config, files)?;
                }
            }
        }
        writeln!(
            index,
            "{}\t{}\t{}\t{}\t{}",
            node.name,
            node.role.as_str(),
            node.index,
            node.memory_mb,
            node.os.as_str()
        )?;
    }
    fs::write(state.join("nodes.tsv"), index)?;

    if render_only {
        println!("rendered cluster files in {}", state.display());
        return Ok(());
    }
    let firmware_code = nokos_files.as_ref().map(|f| f.firmware_code.as_path());
    start_and_wait(nodes, cpus, start + timeout, firmware_code)
}

/// Starts the Ubuntu VMs, then the NokOS workers once the control plane is
/// set up, and waits until every node is Ready.
fn start_and_wait(
    nodes: &[Node],
    cpus: u8,
    deadline: Instant,
    firmware_code: Option<&Path>,
) -> Result<()> {
    let state = state_dir();
    for node in nodes.iter().filter(|n| n.os == Os::Ubuntu) {
        util::run(qemu_command(node, cpus, &state))?;
    }
    let nokos: Vec<&Node> = nodes.iter().filter(|n| n.os == Os::Nokos).collect();
    if let (false, Some(code)) = (nokos.is_empty(), firmware_code) {
        wait_set_up(&nodes[0], deadline)?;
        for node in nokos {
            util::run(nokos_qemu_command(node, cpus, &state, code))?;
        }
    }
    wait_ready(nodes, deadline)?;

    // Kubeconfig for the host, through the forwarded API port.
    let admin = ssh_output(&nodes[0], "sudo cat /etc/kubernetes/admin.conf")?;
    let kubeconfig = admin
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("server:") {
                format!("    server: https://127.0.0.1:{API_HOST_PORT}")
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let kubeconfig_path = state.join("kubeconfig");
    fs::write(&kubeconfig_path, kubeconfig + "\n")?;
    println!("cluster is ready");
    println!("  kubeconfig: {}", kubeconfig_path.display());
    println!("  ssh:        cargo xtask cluster ssh nok-cp");
    Ok(())
}

/// The cloud-init seed and the disk of an Ubuntu node.
fn ubuntu_disks(dir: &Path, base: &Path) -> Result<()> {
    let mut seed = Command::new("cloud-localds");
    seed.arg(format!(
        "--network-config={}",
        dir.join("network-config").display()
    ))
    .arg(dir.join("seed.img"))
    .arg(dir.join("user-data"));
    util::run(seed)?;
    let mut img = Command::new("qemu-img");
    img.args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
        .arg(base)
        .arg(dir.join("disk.qcow2"))
        .arg(DISK_SIZE);
    util::run(img)
}

/// The configuration drive, the disk and the firmware variables of a NokOS
/// worker. The image itself is never written.
fn nokos_disks(dir: &Path, config: &str, files: &NokosFiles) -> Result<()> {
    test_vm::config_drive(dir, "config", config, None)?;
    let mut img = Command::new("qemu-img");
    img.args(["create", "-q", "-f", "qcow2", "-F", "raw", "-b"])
        .arg(&files.image)
        .arg(dir.join("disk.qcow2"))
        .arg(NOKOS_DISK_SIZE);
    util::run(img)?;
    fs::copy(&files.firmware_vars, dir.join("vars.fd"))?;
    Ok(())
}

/// The machine configuration of a NokOS worker (ADR-021). The token stays in
/// the cluster's state directory, which `down` deletes.
fn machine_config(node: &Node, cp_ip: &str, token: &str, ca_crt: &str) -> String {
    let ca: String = ca_crt.lines().map(|l| format!("    {l}\n")).collect();
    format!(
        "version: 1\n\
         hostname: {name}\n\
         network:\n  interface: eth0\n  ipv4:\n    address: {ip}/24\n    gateway: {cp_ip}\n    dns: [{NAT_DNS}]\n\
         cluster:\n  server: https://{cp_ip}:6443\n  ca: |\n{ca}\
         \x20 bootstrap_token: {token}\n\
         \x20 dns: [{CLUSTER_DNS}]\n",
        name = node.name,
        ip = node.ip(),
    )
}

fn check_memory(nodes: &[Node]) -> Result<()> {
    let wanted: u64 = nodes.iter().map(|n| u64::from(n.memory_mb)).sum();
    let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
        return Ok(());
    };
    let available_mb = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .context("MemAvailable not found in /proc/meminfo")?;
    if wanted + HOST_RESERVE_MB > available_mb {
        bail!(
            "VMs need {wanted} MB + {HOST_RESERVE_MB} MB host reserve, \
             but only {available_mb} MB is available"
        );
    }
    Ok(())
}

/// Creates the cluster CA so workers can pin it by hash instead of skipping verification.
fn generate_ca(state: &Path) -> Result<(String, String, String)> {
    let crt = state.join("ca.crt");
    let key = state.join("ca.key");
    let mut req = Command::new("openssl");
    req.args([
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "30",
        "-subj",
        "/CN=kubernetes",
    ])
    .args(["-addext", "basicConstraints=critical,CA:TRUE"])
    .args([
        "-addext",
        "keyUsage=critical,digitalSignature,keyEncipherment,keyCertSign",
    ])
    .arg("-keyout")
    .arg(&key)
    .arg("-out")
    .arg(&crt)
    .stdout(Stdio::null());
    util::run(req)?;

    // sha256 of the DER-encoded SubjectPublicKeyInfo, as kubeadm expects.
    let mut pubkey = Command::new("openssl");
    pubkey.args(["x509", "-noout", "-pubkey", "-in"]).arg(&crt);
    let pem = util::output(pubkey)?;
    let der_path = state.join("ca.pub.der");
    let mut der = Command::new("openssl");
    der.args(["pkey", "-pubin", "-outform", "der", "-out"])
        .arg(&der_path)
        .stdin(Stdio::piped());
    let mut child = der.spawn().context("failed to start openssl")?;
    std::io::Write::write_all(
        child.stdin.as_mut().context("openssl stdin")?,
        pem.as_bytes(),
    )?;
    if !child.wait()?.success() {
        bail!("openssl pkey failed");
    }
    let hash = util::sha256(&der_path)?;
    Ok((fs::read_to_string(&crt)?, fs::read_to_string(&key)?, hash))
}

fn user_data(
    node: &Node,
    pubkey: &str,
    cp_ip: &str,
    token: &str,
    ca_hash: &str,
    ca_crt: &str,
    ca_key: &str,
) -> Result<String> {
    let setup = util::render_template(
        NODE_SETUP,
        &[
            ("ROLE", node.role.as_str()),
            ("K8S_MINOR", K8S_MINOR),
            ("K8S_PKG", K8S_PKG),
            ("SUBNET", SUBNET),
            ("NODE_IP", &node.ip()),
        ],
    )?;
    let kubeadm_template = match node.role {
        Role::ControlPlane => KUBEADM_INIT,
        Role::Worker => KUBEADM_JOIN,
    };
    let kubeadm = util::render_template(
        kubeadm_template,
        &[
            ("TOKEN", token),
            ("NAME", &node.name),
            ("NODE_IP", &node.ip()),
            ("CP_IP", cp_ip),
            ("K8S_VERSION", K8S_VERSION),
            ("CA_HASH", ca_hash),
        ],
    )?;

    let mut files = vec![
        ("/usr/local/sbin/nok-node-setup.sh", "0755", setup),
        ("/etc/nok-cluster/kubeadm.yaml", "0600", kubeadm),
    ];
    if node.role == Role::ControlPlane {
        files.push(("/etc/kubernetes/pki/ca.crt", "0644", ca_crt.to_owned()));
        files.push(("/etc/kubernetes/pki/ca.key", "0600", ca_key.to_owned()));
        files.push(("/etc/nok-cluster/flannel.yaml", "0644", FLANNEL.to_owned()));
    }

    let mut out = String::from("#cloud-config\n");
    writeln!(out, "hostname: {}", node.name)?;
    out.push_str(
        "manage_etc_hosts: true\n\
         ssh_pwauth: false\n\
         users:\n  \
           - name: nok\n    \
             groups: [sudo]\n    \
             shell: /bin/bash\n    \
             sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n    \
             lock_passwd: true\n    \
             ssh_authorized_keys:\n",
    );
    writeln!(out, "      - \"{pubkey}\"")?;
    out.push_str("write_files:\n");
    for (path, mode, content) in &files {
        writeln!(out, "  - path: {path}")?;
        writeln!(out, "    permissions: \"{mode}\"")?;
        writeln!(out, "    encoding: b64")?;
        writeln!(out, "    content: {}", util::base64(content.as_bytes()))?;
    }
    out.push_str("runcmd:\n  - [/usr/local/sbin/nok-node-setup.sh]\n");
    Ok(out)
}

/// The QEMU flags every node shares: CPU, memory, console and process files.
fn qemu_base(node: &Node, cpus: u8, dir: &Path) -> Command {
    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args(["-name", &node.name])
        .args(["-machine", "q35", "-accel", "kvm", "-cpu", "host"])
        .args(["-smp", &cpus.to_string(), "-m", &node.memory_mb.to_string()])
        .args(["-device", "virtio-rng-pci"])
        .args(["-display", "none", "-monitor", "none"])
        .arg("-serial")
        .arg(format!("file:{}", dir.join("console.log").display()))
        .arg("-pidfile")
        .arg(dir.join("qemu.pid"))
        .arg("-daemonize");
    cmd
}

/// The card on the multicast network that links the VMs.
fn cluster_card(cmd: &mut Command, node: &Node) {
    cmd.args([
        "-netdev",
        &format!("socket,id=cluster,mcast={MCAST},localaddr=127.0.0.1"),
    ])
    .args([
        "-device",
        &format!("virtio-net-pci,netdev=cluster,mac={}", node.cluster_mac()),
    ]);
}

fn qemu_command(node: &Node, cpus: u8, state: &Path) -> Command {
    let dir = state.join(&node.name);
    let mut nat = format!("user,id=nat,hostfwd=tcp:127.0.0.1:{}-:22", node.ssh_port());
    if node.role == Role::ControlPlane {
        write!(nat, ",hostfwd=tcp:127.0.0.1:{API_HOST_PORT}-:6443").ok();
    }
    let mut cmd = qemu_base(node, cpus, &dir);
    cmd.arg("-drive")
        .arg(format!(
            "if=virtio,file={}",
            dir.join("disk.qcow2").display()
        ))
        .arg("-drive")
        .arg(format!(
            "if=virtio,format=raw,readonly=on,file={}",
            dir.join("seed.img").display()
        ))
        .args(["-netdev", &nat])
        .args([
            "-device",
            &format!("virtio-net-pci,netdev=nat,mac={}", node.nat_mac()),
        ]);
    cluster_card(&mut cmd, node);
    cmd
}

/// A NokOS worker: UEFI firmware boots the disk; the configuration drive is
/// the second disk, and the cluster card the only one. QEMU restarts the VM
/// when it reboots, as nok-init does once to grow STATE.
fn nokos_qemu_command(node: &Node, cpus: u8, state: &Path, firmware_code: &Path) -> Command {
    let dir = state.join(&node.name);
    let mut cmd = qemu_base(node, cpus, &dir);
    cmd.arg("-drive")
        .arg(format!(
            "if=pflash,format=raw,unit=0,readonly=on,file={}",
            firmware_code.display()
        ))
        .arg("-drive")
        .arg(format!(
            "if=pflash,format=raw,unit=1,file={}",
            dir.join("vars.fd").display()
        ))
        .arg("-drive")
        .arg(format!(
            "if=none,id=disk0,format=qcow2,file={}",
            dir.join("disk.qcow2").display()
        ))
        .args(["-device", "virtio-blk-pci,drive=disk0,bootindex=0"])
        .arg("-drive")
        .arg(format!(
            "if=virtio,format=raw,file={}",
            dir.join("drive-config.img").display()
        ));
    cluster_card(&mut cmd, node);
    cmd
}

/// Stops if a VM exited or node-setup.sh failed on an Ubuntu node.
fn check_nodes(nodes: &[Node]) -> Result<()> {
    for node in nodes {
        let dir = state_dir().join(&node.name);
        if !dir.join("qemu.pid").exists() {
            continue; // Not started yet.
        }
        if !pid_alive(&dir)? {
            logs(40)?;
            bail!("VM {} exited during setup", node.name);
        }
        if node.os == Os::Ubuntu
            && ssh_output(
                node,
                &format!("test -f {SETUP_STATE}/failed && echo failed"),
            )
            .is_ok_and(|s| s.trim() == "failed")
        {
            logs(80)?;
            bail!("node setup failed on {}", node.name);
        }
    }
    Ok(())
}

/// Waits until node-setup.sh is done on the control plane: kubeadm init,
/// flannel and the gateway for NokOS workers.
fn wait_set_up(cp: &Node, deadline: Instant) -> Result<()> {
    let start = Instant::now();
    println!("waiting for the control plane before starting NokOS workers");
    loop {
        check_nodes(std::slice::from_ref(cp))?;
        if ssh_output(cp, &format!("test -f {SETUP_STATE}/done && echo done"))
            .is_ok_and(|s| s.trim() == "done")
        {
            println!(
                "[{:>4}s] control plane is set up",
                start.elapsed().as_secs()
            );
            return Ok(());
        }
        if Instant::now() > deadline {
            logs(80)?;
            bail!("timed out waiting for the control plane to be set up");
        }
        std::thread::sleep(Duration::from_secs(10));
    }
}

fn wait_ready(nodes: &[Node], deadline: Instant) -> Result<()> {
    let start = Instant::now();
    let total = nodes.len();
    let mut last = String::new();
    loop {
        check_nodes(nodes)?;
        let ready = ssh_output(
            &nodes[0],
            "sudo kubectl --kubeconfig /etc/kubernetes/admin.conf get nodes --no-headers 2>/dev/null",
        )
        .unwrap_or_default();
        let ready_count = ready
            .lines()
            .filter(|l| l.split_whitespace().nth(1) == Some("Ready"))
            .count();
        let line = format!("{ready_count}/{total} nodes Ready");
        if line != last {
            println!("[{:>4}s] {line}", start.elapsed().as_secs());
            last = line;
        }
        if ready_count == total {
            return Ok(());
        }
        if Instant::now() > deadline {
            let _ = ssh_run(
                &nodes[0],
                "sudo kubectl --kubeconfig /etc/kubernetes/admin.conf get nodes,pods -A -o wide",
            );
            logs(80)?;
            bail!("timed out: {last}");
        }
        std::thread::sleep(Duration::from_secs(15));
    }
}

fn smoke(timeout: Duration, cadvisor_metrics: bool) -> Result<()> {
    let cp = control_plane()?;
    // flannel and kube-proxy run on every node, the workers included (WBS 3.10).
    let admin = "sudo kubectl --kubeconfig /etc/kubernetes/admin.conf";
    for (namespace, daemonset) in [
        ("kube-flannel", "kube-flannel-ds"),
        ("kube-system", "kube-proxy"),
    ] {
        let rollout = format!(
            "{admin} -n {namespace} rollout status ds/{daemonset} --timeout={}s",
            timeout.as_secs()
        );
        if let Err(e) = ssh_run(&cp, &rollout) {
            let _ = ssh_run(
                &cp,
                &format!("{admin} -n {namespace} get pods,events -o wide"),
            );
            return Err(e.context(format!("{daemonset} is not running on every node")));
        }
    }
    let manifest = util::render_template(SMOKE, &[("AGNHOST_VERSION", AGNHOST_VERSION)])?;
    let mut apply = ssh_command(&cp);
    apply
        .arg("sudo kubectl --kubeconfig /etc/kubernetes/admin.conf apply -f -")
        .stdin(Stdio::piped());
    eprintln!("+ kubectl apply -f tests/cluster/smoke.yaml");
    let mut child = apply.spawn()?;
    std::io::Write::write_all(
        child.stdin.as_mut().context("ssh stdin")?,
        manifest.as_bytes(),
    )?;
    drop(child.stdin.take());
    if !child.wait()?.success() {
        bail!("kubectl apply failed");
    }
    let kubectl = "sudo kubectl --kubeconfig /etc/kubernetes/admin.conf -n nok-smoke";
    let wait = format!(
        "{kubectl} wait --for=condition=complete job/client --timeout={}s",
        timeout.as_secs()
    );
    let result = ssh_run(&cp, &wait).and_then(|()| {
        // The control plane is tainted, so the server runs on a worker.
        let placed = ssh_output(
            &cp,
            &format!("{kubectl} get pods -l app=server -o jsonpath='{{.items[*].spec.nodeName}}'"),
        )?;
        let nodes = saved_nodes()?;
        server_on_worker(&placed, &nodes)?;
        streaming(&cp, kubectl)?;
        if cadvisor_metrics {
            cadvisor::check(&state_dir(), &nodes)?;
        }
        Ok(())
    });
    let _ = ssh_run(&cp, &format!("{kubectl} get pods -o wide"));
    if result.is_err() {
        let _ = ssh_run(
            &cp,
            &format!("{kubectl} get all,events -o wide; {kubectl} logs job/client --tail=50"),
        );
    }
    let _ = ssh_run(
        &cp,
        "sudo kubectl --kubeconfig /etc/kubernetes/admin.conf delete namespace nok-smoke --wait=false",
    );
    result.context("smoke test failed")?;
    println!("PASS: flannel and kube-proxy run on every node");
    println!("PASS: Pod reached Service server.nok-smoke via cluster DNS");
    println!("PASS: kubectl exec and port-forward reached the server Pod");
    Ok(())
}

/// `kubectl exec` and `kubectl port-forward` into the server Pod on the
/// worker go through kubelet to nokd's streaming server (WBS 3.11).
fn streaming(cp: &Node, kubectl: &str) -> Result<()> {
    // Errors go to the output too, so a failure shows why.
    let exec = ssh_output(
        cp,
        &format!("{kubectl} exec deploy/server -- /agnhost --help 2>&1; true"),
    )?;
    if !exec.contains("netexec") {
        bail!("kubectl exec: unexpected output:\n{exec}");
    }
    // netexec answers /hostname with the Pod's name.
    let forward = format!(
        "{kubectl} port-forward deploy/server 18080:8080 >/tmp/nok-pf.log 2>&1 & pf=$!; \
         for i in $(seq 30); do curl -sf http://127.0.0.1:18080/hostname && break; sleep 1; done; \
         kill $pf; echo; cat /tmp/nok-pf.log"
    );
    let answer = ssh_output(cp, &forward)?;
    if !answer.contains("server-") {
        bail!("kubectl port-forward: no answer from the Pod:\n{answer}");
    }
    Ok(())
}

/// Checks that the server Pods (`nodes`: their node names, as kubectl prints
/// them) are on workers, and says which OS those run.
fn server_on_worker(placed: &str, nodes: &[Node]) -> Result<()> {
    let mut names = placed.split_whitespace().peekable();
    if names.peek().is_none() {
        bail!("the server Pod has no node");
    }
    for name in names {
        let Some(node) = nodes
            .iter()
            .find(|n| n.name == name && n.role == Role::Worker)
        else {
            bail!("the server Pod runs on {name}, not on a worker");
        };
        println!("server Pod runs on {name} ({})", node.os.as_str());
    }
    Ok(())
}

fn status() -> Result<()> {
    let nodes = saved_nodes()?;
    if nodes.is_empty() {
        println!("no cluster (run `cargo xtask cluster up`)");
        return Ok(());
    }
    for node in &nodes {
        let alive = pid_alive(&state_dir().join(&node.name))?;
        let ssh = match node.os {
            Os::Ubuntu => format!("ssh :{}", node.ssh_port()),
            Os::Nokos => "no ssh".to_owned(),
        };
        println!(
            "{:<8} {:<14} {:<7} {:<11} {:<10} {}",
            node.name,
            node.role.as_str(),
            node.os.as_str(),
            node.ip(),
            ssh,
            if alive { "running" } else { "stopped" }
        );
    }
    if let Some(cp) = nodes.iter().find(|n| n.role == Role::ControlPlane) {
        let _ = ssh_run(
            cp,
            "sudo kubectl --kubeconfig /etc/kubernetes/admin.conf get nodes -o wide",
        );
    }
    Ok(())
}

fn logs(lines: usize) -> Result<()> {
    for node in saved_nodes()? {
        let console = state_dir().join(&node.name).join("console.log");
        let count = match node.os {
            Os::Ubuntu => lines,
            Os::Nokos => lines * NOKOS_LOG_FACTOR,
        };
        println!(
            "==== {} serial console (last {count} lines) ====",
            node.name
        );
        let text = fs::read_to_string(&console).unwrap_or_default();
        let all: Vec<&str> = text.lines().collect();
        for l in &all[all.len().saturating_sub(count)..] {
            println!("{l}");
        }
        if node.os == Os::Nokos {
            continue;
        }
        println!(
            "==== {} /var/log/nok-node-setup.log (last {lines} lines) ====",
            node.name
        );
        let _ = ssh_run(
            &node,
            &format!("sudo tail -n {lines} /var/log/nok-node-setup.log"),
        );
    }
    Ok(())
}

fn down() -> Result<()> {
    let state = state_dir();
    for (name, pid) in running_nodes()?.collect::<Vec<_>>() {
        println!("stopping {name} (pid {pid})");
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }
    // Give QEMU a moment, then force-stop anything left.
    let deadline = Instant::now() + Duration::from_secs(10);
    while running_nodes()?.next().is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
    }
    for (name, pid) in running_nodes()?.collect::<Vec<_>>() {
        println!("killing {name} (pid {pid})");
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
    if state.exists() {
        fs::remove_dir_all(&state)?;
    }
    println!("cluster removed");
    Ok(())
}

fn saved_nodes() -> Result<Vec<Node>> {
    let Ok(text) = fs::read_to_string(state_dir().join("nodes.tsv")) else {
        return Ok(Vec::new());
    };
    text.lines().map(parse_node).collect()
}

fn parse_node(line: &str) -> Result<Node> {
    let f: Vec<&str> = line.split('\t').collect();
    let [name, role, index, memory, os] = f[..] else {
        bail!("bad nodes.tsv line: {line}");
    };
    Ok(Node {
        name: name.to_owned(),
        role: if role == "control-plane" {
            Role::ControlPlane
        } else {
            Role::Worker
        },
        os: if os == "nokos" { Os::Nokos } else { Os::Ubuntu },
        index: index.parse()?,
        memory_mb: memory.parse()?,
    })
}

fn control_plane() -> Result<Node> {
    saved_nodes()?
        .into_iter()
        .find(|n| n.role == Role::ControlPlane)
        .context("no cluster (run `cargo xtask cluster up`)")
}

fn running_nodes() -> Result<impl Iterator<Item = (String, u32)>> {
    let mut running = Vec::new();
    for node in saved_nodes()? {
        let dir = state_dir().join(&node.name);
        if let Some(pid) = read_pid(&dir)
            && pid_alive(&dir)?
        {
            running.push((node.name, pid));
        }
    }
    Ok(running.into_iter())
}

fn read_pid(dir: &Path) -> Option<u32> {
    fs::read_to_string(dir.join("qemu.pid"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn pid_alive(dir: &Path) -> Result<bool> {
    let Some(pid) = read_pid(dir) else {
        return Ok(false);
    };
    // Only count it if the process is still QEMU (PIDs get reused).
    Ok(fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim().starts_with("qemu")))
}

fn ssh_command(node: &Node) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.arg("-i")
        .arg(state_dir().join("id_ed25519"))
        .args(["-p", &node.ssh_port().to_string()])
        .args([
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
        ])
        .args([
            "-o",
            "LogLevel=ERROR",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "BatchMode=yes",
        ])
        .arg("nok@127.0.0.1");
    cmd
}

fn ssh_output(node: &Node, remote: &str) -> Result<String> {
    let mut cmd = ssh_command(node);
    cmd.arg(remote).stderr(Stdio::null());
    let out = cmd.output()?;
    if !out.status.success() {
        bail!("ssh {} failed: {remote}", node.name);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn ssh_run(node: &Node, remote: &str) -> Result<()> {
    let mut cmd = ssh_command(node);
    cmd.arg(remote);
    util::run(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_layout_fits_ci_host() {
        let nodes = layout(1, Os::Nokos, 3072, 2048);
        let total: u32 = nodes.iter().map(|n| n.memory_mb).sum();
        // nokos-ci has 10 GB; keep VMs well under that.
        assert!(
            u64::from(total) + HOST_RESERVE_MB <= 8192,
            "total {total} MB"
        );
        assert_eq!(nodes[0].ip(), "10.77.0.10");
        assert_eq!(nodes[1].ip(), "10.77.0.11");
        assert_eq!(nodes[1].ssh_port(), 2221);
        assert_eq!((nodes[0].os, nodes[1].os), (Os::Ubuntu, Os::Nokos));
    }

    #[test]
    fn templates_render_without_leftovers() {
        let nodes = layout(1, Os::Ubuntu, 3072, 2048);
        for node in &nodes {
            let ud = user_data(
                node,
                "ssh-ed25519 AAAA test",
                "10.77.0.10",
                "abcdef.0123456789abcdef",
                "00",
                "CRT",
                "KEY",
            )
            .unwrap();
            assert!(ud.starts_with("#cloud-config\n"));
            assert!(ud.contains("/etc/nok-cluster/kubeadm.yaml"));
            assert_eq!(
                ud.contains("/etc/kubernetes/pki/ca.key"),
                node.role == Role::ControlPlane
            );
        }
        util::render_template(SMOKE, &[("AGNHOST_VERSION", AGNHOST_VERSION)]).unwrap();
    }

    #[test]
    fn node_setup_defines_home_before_kubectl() {
        // cloud-init runcmd has no HOME; kubectl wants it for its cache.
        let home = NODE_SETUP
            .find("export HOME=/root")
            .expect("node-setup.sh must export HOME");
        let flannel = NODE_SETUP
            .find("apply -f /etc/nok-cluster/flannel.yaml")
            .unwrap();
        assert!(home < flannel);
    }

    #[test]
    fn flannel_uses_nftables_and_the_cluster_cards() {
        assert!(FLANNEL.contains("\"EnableNFTables\": true"));
        assert!(FLANNEL.contains("- --iface=cluster0\n        - --iface=eth0\n"));
        assert!(FLANNEL.contains("\"Network\": \"10.244.0.0/16\""));
        assert!(KUBEADM_INIT.contains("podSubnet: 10.244.0.0/16"));
        assert!(KUBEADM_INIT.contains("serviceSubnet: 10.96.0.0/12"));
        assert!(KUBEADM_INIT.contains("mode: nftables"));
    }

    #[test]
    fn node_setup_masquerades_the_cluster_network() {
        let setup = util::render_template(
            NODE_SETUP,
            &[
                ("ROLE", "control-plane"),
                ("K8S_MINOR", K8S_MINOR),
                ("K8S_PKG", K8S_PKG),
                ("SUBNET", SUBNET),
                ("NODE_IP", "10.77.0.10"),
            ],
        )
        .unwrap();
        // Not by the NAT card's name: cloud-init may fail to rename it.
        assert!(setup.contains(
            "ip saddr 10.77.0.0/24 oifname != \"cluster0\" \
             ip daddr != { 10.77.0.0/24, 10.244.0.0/16, 10.96.0.0/12 } masquerade"
        ));
        assert!(setup.contains("grep -qF \" 10.77.0.10/\""));
        assert!(!NETWORK_CONFIG.contains("set-name: nat0"));
    }

    #[test]
    fn nokos_worker_configuration_joins_the_control_plane() {
        let nodes = layout(1, Os::Nokos, 3072, 2048);
        let ca = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
        let text = machine_config(&nodes[1], "10.77.0.10", "abcdef.0123456789abcdef", ca);
        assert!(text.contains("  ca: |\n    -----BEGIN CERTIFICATE-----\n    MIIB\n"));
        let config = nok_config::parse(text.as_bytes()).expect("parses as nokd does");
        assert_eq!(config.hostname.unwrap().as_str(), "nok-w1");
        let network = config.network.unwrap();
        assert_eq!(network.interface.as_deref(), Some("eth0"));
        // Static: the address and the control plane as the gateway.
        let mode = format!("{:?}", network.mode);
        assert!(
            mode.starts_with("Static") && mode.contains("10.77.0.11"),
            "{mode}"
        );
        assert!(mode.contains("10.77.0.10"), "{mode}");
        let cluster = config.cluster.unwrap();
        assert_eq!(cluster.server, "https://10.77.0.10:6443");
        assert_eq!(cluster.bootstrap_token.expose(), "abcdef.0123456789abcdef");
        assert_eq!(
            cluster.dns,
            [CLUSTER_DNS.parse::<std::net::Ipv4Addr>().unwrap()]
        );
    }

    #[test]
    fn qemu_command_links_nodes_on_multicast_network() {
        let nodes = layout(1, Os::Ubuntu, 3072, 2048);
        let cp = util::render(&qemu_command(&nodes[0], 2, Path::new("/s")));
        let w = util::render(&qemu_command(&nodes[1], 2, Path::new("/s")));
        assert!(cp.contains("hostfwd=tcp:127.0.0.1:16443-:6443"));
        assert!(!w.contains("16443"));
        for line in [&cp, &w] {
            assert!(line.contains(&format!("mcast={MCAST}")));
            assert!(line.contains("-accel kvm"));
        }
        assert!(cp.contains("-m 3072") && w.contains("-m 2048"));
    }

    #[test]
    fn nokos_worker_boots_the_disk_with_only_the_cluster_card() {
        let nodes = layout(1, Os::Nokos, 3072, 2048);
        let w = util::render(&nokos_qemu_command(
            &nodes[1],
            2,
            Path::new("/s"),
            Path::new("/ovmf/code.fd"),
        ));
        assert!(w.contains("file=/ovmf/code.fd") && w.contains("file=/s/nok-w1/vars.fd"));
        assert!(w.contains("virtio-blk-pci,drive=disk0,bootindex=0"));
        assert!(w.contains("file=/s/nok-w1/drive-config.img"));
        assert!(w.contains(&format!("mcast={MCAST}")));
        assert!(!w.contains("user,") && !w.contains("hostfwd"));
        // nok-init reboots once to grow STATE.
        assert!(!w.contains("-no-reboot"));
        assert!(w.contains("-m 2048"));
    }

    #[test]
    fn server_must_run_on_a_worker() {
        let nodes = layout(1, Os::Nokos, 3072, 2048);
        assert!(server_on_worker("nok-w1", &nodes).is_ok());
        assert!(server_on_worker("nok-cp", &nodes).is_err());
        assert!(server_on_worker("", &nodes).is_err());
        assert!(server_on_worker("nok-w1 nok-w9", &nodes).is_err());
    }

    #[test]
    fn nodes_file_keeps_the_os() {
        let node = parse_node("nok-w1\tworker\t1\t2048\tnokos").unwrap();
        assert_eq!(
            (node.role, node.os, node.index),
            (Role::Worker, Os::Nokos, 1)
        );
        assert!(parse_node("nok-w1\tworker\t1\t2048").is_err());
    }
}
