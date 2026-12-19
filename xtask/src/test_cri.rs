//! `cargo xtask test cri`: the CRI socket of nok-cri, checked with crictl.
//!
//! Serves nok-cri on a socket under target/ in this process and runs the
//! pinned crictl against it: the same code nokd serves at /run/nok/cri.sock,
//! without a VM. Linux x86_64 only (the server, kvm.yml).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::sync::watch;

use crate::util::{self, Pinned};

/// cri-tools of the same minor as kubelet (#94 decision 7).
const CRICTL: Pinned = Pinned {
    url: "https://github.com/kubernetes-sigs/cri-tools/releases/download/v1.37.0/crictl-v1.37.0-linux-amd64.tar.gz",
    sha256: "67c983ee8a6bbce73d39a186e633c5fe4f8a70e62171ac3bd92a9c1b2c601670",
    file: "crictl-v1.37.0-linux-amd64.tar.gz",
};

/// Hard limit for one crictl call, past crictl's own `--timeout`.
const CALL_LIMIT: &str = "30";

/// One crictl call and what its output must hold.
struct Check {
    args: &'static [&'static str],
    /// Whether crictl must succeed; an unimplemented RPC makes it fail.
    succeeds: bool,
    /// Text that must all be in stdout and stderr together.
    expect: &'static [&'static str],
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
    },
    Check {
        args: &["info", "-o", "json"],
        succeeds: true,
        expect: &[
            "\"RuntimeReady\"",
            "\"NetworkReady\"",
            "\"NetworkPluginNotReady\"",
        ],
    },
    Check {
        args: &["runtime-config"],
        succeeds: true,
        expect: &["cgroup driver:", "CGROUPFS"],
    },
    // Sandboxes (WBS 3.5): this server cannot make any without root, so the
    // list is empty: `-q` prints no IDs.
    Check {
        args: &["pods", "-q"],
        succeeds: true,
        expect: &[],
    },
    // Not implemented yet (WBS 3.7): the error must reach crictl.
    Check {
        args: &["images"],
        succeeds: false,
        expect: &["code = Unimplemented"],
    },
];

pub fn run() -> Result<()> {
    if std::env::consts::OS != "linux" || std::env::consts::ARCH != "x86_64" {
        bail!("cargo xtask test cri runs on Linux x86_64 only (the server, kvm.yml)");
    }
    let work = util::target_dir().join("xtask").join("test-cri");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work)?;
    let crictl = unpack_crictl(&work)?;
    let socket = work.join("cri.sock");
    let config = work.join("crictl.yaml");
    let endpoint = format!("unix://{}", socket.display());
    fs::write(
        &config,
        format!("runtime-endpoint: {endpoint}\nimage-endpoint: {endpoint}\ntimeout: 10\n"),
    )?;

    let (stop, stopping) = watch::channel(false);
    let server = {
        let socket = socket.clone();
        let sandboxes = work.join("sandboxes");
        std::thread::spawn(move || -> Result<()> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            // Without root no sandbox can be made; listing still works.
            let pods =
                nok_cri::sandbox::Pods::open(sandboxes, Arc::new(nok_cri::sandbox::NoSandboxes))?;
            let runtime_service = nok_cri::Runtime::new(Arc::new(pods));
            runtime.block_on(nok_cri::serve(
                &socket,
                runtime_service,
                nok_cri::NoImages,
                stopping,
            ))?;
            Ok(())
        })
    };
    let checked = wait_for(&socket).and_then(|()| {
        CHECKS
            .iter()
            .try_for_each(|check| run_check(&crictl, &config, check))
    });
    let _ = stop.send(true);
    let served = server
        .join()
        .map_err(|_| anyhow::anyhow!("the CRI server thread panicked"))?;
    checked?;
    served.context("CRI server")?;
    if socket.exists() {
        bail!("{} is left after the server stopped", socket.display());
    }
    println!("CRI socket: {} crictl checks passed", CHECKS.len());
    Ok(())
}

fn unpack_crictl(work: &Path) -> Result<PathBuf> {
    let archive = util::fetch(&CRICTL)?;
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

fn run_check(crictl: &Path, config: &Path, check: &Check) -> Result<()> {
    let mut cmd = Command::new("timeout");
    cmd.args(["-k", "5", CALL_LIMIT])
        .arg(crictl)
        .arg("--config")
        .arg(config)
        .args(check.args);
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
    println!("crictl {name}: ok");
    Ok(())
}
