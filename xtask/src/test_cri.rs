//! `cargo xtask test cri`: the CRI socket of nok-cri, checked with crictl.
//!
//! Serves nok-cri on a socket under target/ in this process and runs the
//! pinned crictl against it: the same code nokd serves at /run/nok/cri.sock,
//! without a VM. Images come from the xtask registry on 127.0.0.1
//! ([`crate::test_registry`]). Linux x86_64 (the server, kvm.yml) or
//! aarch64 (`cargo xtask builder run cargo xtask test cri` on a Mac).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::sync::watch;

use crate::test_registry;
use crate::util::{self, Pinned};

/// cri-tools of the same minor as kubelet (#94 decision 7).
const CRICTL: Pinned = Pinned {
    url: "https://github.com/kubernetes-sigs/cri-tools/releases/download/v1.37.0/crictl-v1.37.0-linux-amd64.tar.gz",
    sha256: "67c983ee8a6bbce73d39a186e633c5fe4f8a70e62171ac3bd92a9c1b2c601670",
    file: "crictl-v1.37.0-linux-amd64.tar.gz",
};
/// The same for an arm64 builder (Apple Silicon), to run this before kvm.yml.
const CRICTL_ARM64: Pinned = Pinned {
    url: "https://github.com/kubernetes-sigs/cri-tools/releases/download/v1.37.0/crictl-v1.37.0-linux-arm64.tar.gz",
    sha256: "c9dfdf9ebc353a0027c88622206a5e90ee6f0e78cfabf1a9ef4dc575298fd555",
    file: "crictl-v1.37.0-linux-arm64.tar.gz",
};

/// Hard limit for one crictl call, past crictl's own `--timeout`.
const CALL_LIMIT: &str = "30";

/// Stands for the test image of the xtask registry in [`Check::args`].
const IMAGE: &str = "{image}";

/// One crictl call and what its output must hold.
struct Check {
    args: &'static [&'static str],
    /// Whether crictl must succeed; an unimplemented RPC makes it fail.
    succeeds: bool,
    /// Text that must all be in stdout and stderr together.
    expect: &'static [&'static str],
    /// Text that must not be there.
    absent: &'static [&'static str],
}

const CHECKS: &[Check] = &[
    Check {
        args: &["version"],
        succeeds: true,
        expect: &[
            "Version:  0.1.0",
            "RuntimeName:  nok",
            "RuntimeApiVersion:  v1",
        ],
        absent: &[],
    },
    Check {
        args: &["info", "-o", "json"],
        succeeds: true,
        expect: &[
            "\"RuntimeReady\"",
            "\"NetworkReady\"",
            "\"NetworkPluginNotReady\"",
        ],
        absent: &[],
    },
    Check {
        args: &["runtime-config"],
        succeeds: true,
        expect: &["cgroup driver:", "CGROUPFS"],
        absent: &[],
    },
    // Sandboxes (WBS 3.5): this server cannot make any without root, so the
    // list is empty: `-q` prints no IDs.
    Check {
        args: &["pods", "-q"],
        succeeds: true,
        expect: &[],
        absent: &[],
    },
    // Containers (WBS 3.8): none can run here either; the list answers.
    Check {
        args: &["ps", "-a", "-q"],
        succeeds: true,
        expect: &[],
        absent: &[],
    },
    // Images (WBS 3.7), from the xtask registry over plain HTTP.
    Check {
        args: &["pull", IMAGE],
        succeeds: true,
        expect: &["Image is up to date for sha256:"],
        absent: &[],
    },
    Check {
        args: &["images"],
        succeeds: true,
        expect: &["nokos/check"],
        absent: &[],
    },
    Check {
        args: &["inspecti", IMAGE],
        succeeds: true,
        expect: &["\"repoTags\"", "nokos/check:1", "\"repoDigests\""],
        absent: &[],
    },
    Check {
        args: &["imagefsinfo"],
        succeeds: true,
        expect: &["imageFilesystems", "usedBytes"],
        absent: &[],
    },
    Check {
        args: &["rmi", IMAGE],
        succeeds: true,
        expect: &["Deleted:"],
        absent: &[],
    },
    Check {
        args: &["images"],
        succeeds: true,
        expect: &[],
        absent: &["nokos/check"],
    },
];

pub fn run() -> Result<()> {
    let arch = std::env::consts::ARCH;
    if std::env::consts::OS != "linux" || !matches!(arch, "x86_64" | "aarch64") {
        bail!("cargo xtask test cri runs on Linux x86_64 or aarch64 (kvm.yml, the builder)");
    }
    let work = util::target_dir().join("xtask").join("test-cri");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work)?;
    let crictl = unpack_crictl(&work)?;
    // In the temporary directory: a builder's bind mount of a Mac folder
    // cannot hold a socket, and the path stays short.
    let socket_dir = std::env::temp_dir().join(format!("nok-test-cri-{}", std::process::id()));
    fs::create_dir_all(&socket_dir)?;
    let socket = socket_dir.join("cri.sock");
    let config = work.join("crictl.yaml");
    let endpoint = format!("unix://{}", socket.display());
    fs::write(
        &config,
        format!("runtime-endpoint: {endpoint}\nimage-endpoint: {endpoint}\ntimeout: 10\n"),
    )?;

    // The registry's image needs a file to carry; nothing runs it here.
    let payload = work.join("payload");
    fs::write(&payload, b"not run by this test\n")?;
    let port = test_registry::start(&work.join("registry"), &payload, &[])?;
    let registry = format!("127.0.0.1:{port}");
    let image = format!(
        "{registry}/{}:{}",
        test_registry::REPOSITORY,
        test_registry::TAG
    );

    let (stop, stopping) = watch::channel(false);
    let server = {
        let socket = socket.clone();
        let work = work.clone();
        std::thread::spawn(move || -> Result<()> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            // Without root, sandboxes and containers are of the host
            // (WBS 3.11): the streaming code runs on them unchanged.
            let (sandboxes, backend) = backends(&work);
            let pods = Arc::new(nok_cri::sandbox::Pods::open(
                work.join("sandboxes"),
                sandboxes,
            )?);
            let containers = Arc::new(nok_cri::containers::Containers::open(
                work.join("containers-records"),
                backend,
                Arc::clone(&pods),
            )?);
            let images = images(&work, &registry)?;
            runtime.block_on(async {
                let (streaming, listener) =
                    nok_cri::streaming::Streaming::bind(Arc::clone(&containers), Arc::clone(&pods))
                        .await?;
                tokio::spawn(nok_cri::streaming::serve(
                    listener,
                    Arc::clone(&streaming),
                    stopping.clone(),
                ));
                let runtime_service =
                    nok_cri::Runtime::new(pods, containers).with_streaming(streaming);
                nok_cri::serve(&socket, runtime_service, images, stopping).await?;
                anyhow::Ok(())
            })?;
            Ok(())
        })
    };
    let mut count = CHECKS.len();
    let checked = wait_for(&socket)
        .and_then(|()| {
            CHECKS
                .iter()
                .try_for_each(|check| run_check(&crictl, &config, check, &image))
        })
        .and_then(|()| {
            count += streaming_checks(&crictl, &config, &work)?;
            Ok(())
        });
    let _ = stop.send(true);
    let served = server
        .join()
        .map_err(|_| anyhow::anyhow!("the CRI server thread panicked"))?;
    // A server that failed explains a failed check, so it comes first.
    served.context("CRI server")?;
    checked?;
    if socket.exists() {
        bail!("{} is left after the server stopped", socket.display());
    }
    let _ = fs::remove_dir(&socket_dir);
    println!("CRI socket: {count} crictl checks passed");
    Ok(())
}

#[cfg(target_os = "linux")]
type Backends = (
    Arc<dyn nok_cri::sandbox::Backend>,
    Arc<dyn nok_cri::containers::Backend>,
);

/// Host sandboxes and containers (WBS 3.11).
#[cfg(target_os = "linux")]
fn backends(work: &Path) -> Backends {
    use crate::test_cri_fake::{HostContainers, HostSandboxes};
    (
        // Pods keeps its records in the directory the backend makes.
        Arc::new(HostSandboxes {
            root: work.join("sandboxes"),
        }),
        Arc::new(HostContainers::new(&work.join("rootfs"))),
    )
}

#[cfg(not(target_os = "linux"))]
fn backends(
    _work: &Path,
) -> (
    Arc<dyn nok_cri::sandbox::Backend>,
    Arc<dyn nok_cri::containers::Backend>,
) {
    (
        Arc::new(nok_cri::sandbox::NoSandboxes),
        Arc::new(nok_cri::containers::NoContainers),
    )
}

#[cfg(target_os = "linux")]
fn streaming_checks(crictl: &Path, config: &Path, work: &Path) -> Result<usize> {
    crate::test_cri_streaming::run(crictl, config, work)
}

#[cfg(not(target_os = "linux"))]
fn streaming_checks(_crictl: &Path, _config: &Path, _work: &Path) -> Result<usize> {
    bail!("the streaming checks run on Linux only")
}

/// The image service on a store under `work`, which may use `registry`
/// over plain HTTP.
#[cfg(target_os = "linux")]
fn images(work: &Path, registry: &str) -> Result<nok_cri::images::Images> {
    use nok_image::registry::client::Client;
    use nok_image::registry::config::RegistryConfig;
    use nok_image::registry::http::roots_from;
    use nok_image::store::Store;
    use nok_image::unpack::apply::Options;
    use nok_image::unpack::layers::Layers;

    let store = Store::open(work.join("images"))?;
    let layers = Layers::open(&store, Options::for_this_process())?;
    let mut config = RegistryConfig::default();
    config.insecure.insert(registry.to_owned());
    let client = Client::new(config, roots_from(Vec::new()))?;
    Ok(nok_cri::images::Images::new(
        Arc::new(store),
        Arc::new(layers),
        Arc::new(client),
        work.join("containers"),
    ))
}

#[cfg(not(target_os = "linux"))]
fn images(_work: &Path, _registry: &str) -> Result<nok_cri::NoImages> {
    bail!("the image service runs on Linux only")
}

fn unpack_crictl(work: &Path) -> Result<PathBuf> {
    let pinned = if std::env::consts::ARCH == "aarch64" {
        &CRICTL_ARM64
    } else {
        &CRICTL
    };
    let archive = util::fetch(pinned)?;
    let mut tar = Command::new("tar");
    tar.arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(work)
        .arg("crictl");
    util::run(tar)?;
    Ok(work.join("crictl"))
}

fn wait_for(socket: &Path) -> Result<()> {
    let started = Instant::now();
    while !socket.exists() {
        if started.elapsed() > Duration::from_secs(10) {
            bail!("{} did not appear", socket.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn run_check(crictl: &Path, config: &Path, check: &Check, image: &str) -> Result<()> {
    let args: Vec<&str> = check
        .args
        .iter()
        .map(|arg| if *arg == IMAGE { image } else { arg })
        .collect();
    let mut cmd = Command::new("timeout");
    cmd.args(["-k", "5", CALL_LIMIT])
        .arg(crictl)
        .arg("--config")
        .arg(config)
        .args(&args);
    let output = cmd
        .output()
        .with_context(|| format!("run {}", util::render(&cmd)))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let name = check.args.join(" ");
    if output.status.success() != check.succeeds {
        bail!(
            "crictl {name}: {}, expected {}\n{text}",
            output.status,
            if check.succeeds { "success" } else { "failure" }
        );
    }
    if let Some(missing) = check.expect.iter().find(|e| !text.contains(*e)) {
        bail!("crictl {name}: {missing:?} not in the output\n{text}");
    }
    if let Some(found) = check.absent.iter().find(|a| text.contains(*a)) {
        bail!("crictl {name}: {found:?} is in the output\n{text}");
    }
    println!("crictl {name}: ok");
    Ok(())
}
