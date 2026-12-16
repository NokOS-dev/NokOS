//! Checks a test VM from outside, through a port forwarded on 127.0.0.1.
//!
//! The VM has certificates made for this test only, so another machine cannot
//! answer or be rebooted by mistake.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::test_pki::{client_san, make_ca, make_cert};
use crate::util;

const PATIENCE: Duration = Duration::from_secs(60);

/// Stages of a boot from the initramfs with the management API, in the order
/// they must happen. `api.open` only has to come after `nokd.start`.
const STAGES: &[&str] = &[
    "kernel",
    "init.start",
    "init.mounts",
    "state.done",
    "nokd.start",
    "config.loaded",
    "network.up",
    "time.sync",
];

/// Checks the output of `nokctl boot-timeline`.
fn check_stages(output: &str) -> Result<()> {
    // "name  1.234 s  +0.100 s  detail"; the header and the last line have no
    // time.
    let times: Vec<(&str, f64)> = output
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?;
            let at = words.next()?.parse().ok()?;
            Some((name, at))
        })
        .collect();
    let at = |name: &str| {
        times
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, at)| *at)
            .with_context(|| format!("stage {name} missing"))
    };
    let mut last = 0.0;
    for name in STAGES {
        let time = at(name)?;
        ensure!(time >= last, "stage {name} at {time} s comes too early");
        last = time;
    }
    ensure!(
        at("api.open")? >= at("nokd.start")?,
        "the API opened before nokd started"
    );
    ensure!(
        output.contains("by the node clock, boot id "),
        "no boot time although the clock is synchronized"
    );
    Ok(())
}

/// Makes new certificates in `dir`.
pub fn make_certificates(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    make_ca(dir, "ca");
    make_cert(dir, "ca", "node", "serverAuth", "IP:127.0.0.1");
    for role in ["reader", "operator", "admin"] {
        make_cert(dir, "ca", role, "clientAuth", &client_san(role));
    }
    make_ca(dir, "other");
    make_cert(dir, "other", "stranger", "clientAuth", &client_san("admin"));
    Ok(())
}

/// Builds nokctl for this machine.
pub fn build_nokctl() -> Result<PathBuf> {
    let mut cargo = Command::new(util::env_or("CARGO", "cargo"));
    cargo
        .current_dir(util::workspace_root())
        .args(["build", "--package", "nokctl"]);
    util::run(cargo)?;
    Ok(std::path::absolute(
        util::target_dir().join("debug").join("nokctl"),
    )?)
}

/// A port on 127.0.0.1 that is free now.
pub fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

/// The management API of the VM, as seen from outside.
#[derive(Debug)]
pub struct Outside<'a> {
    pub nokctl: &'a Path,
    pub pki: &'a Path,
    pub port: u16,
}

impl Outside<'_> {
    /// Ends by rebooting the VM. `address` is the address it should have.
    pub fn check(&self, address: &str) -> Result<()> {
        let version = self.wait_for_version()?;
        ensure!(version.contains("\nnokd "), "no node version: {version}");

        self.expect_log("kernel", "Linux version")?;
        self.expect_log("nok-init", "started as pid 1")?;
        self.expect_log("nokd", address)?;
        // The clock was set hours ahead before; the API still works after
        // the jump, and nokd keeps checking the time.
        self.wait_for_log("nokd", "time synchronized")?;
        self.check_boot_timeline()?;

        // The same request with and without a certificate.
        let code = self.curl(&["--cert", "reader.crt", "--key", "reader.key"])?;
        ensure!(code != "000", "a client with a certificate was refused");
        let code = self.curl(&[])?;
        ensure!(code == "000", "a client without certificate got {code}");
        self.expect_exit("stranger", &["reboot", "--yes"], 3)?;

        self.expect_exit("reader", &["reboot", "--yes"], 4)?;
        self.expect_log("nokd", "reader-user")?;
        self.expect_log("nokd", "refused")?;

        let output = self.expect_exit("operator", &["reboot", "--yes"], 0)?;
        ensure!(output.contains("reboot requested"), "{output}");
        Ok(())
    }

    /// Every stage of a booted node is there, in order (WBS 1.12). The times
    /// are printed for the CI log, not judged.
    fn check_boot_timeline(&self) -> Result<()> {
        let start = Instant::now();
        loop {
            let output = self.expect_exit("reader", &["boot-timeline"], 0)?;
            match check_stages(&output) {
                Ok(()) => {
                    println!("boot timeline:\n{output}");
                    return Ok(());
                }
                // The time stage follows the log line a moment later.
                Err(e) if start.elapsed() > PATIENCE => {
                    return Err(e.context(format!("boot timeline:\n{output}")));
                }
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    }

    pub(crate) fn wait_for_version(&self) -> Result<String> {
        let start = Instant::now();
        loop {
            let output = self.nokctl("reader", &["version"])?;
            if output.status.success() {
                return Ok(String::from_utf8(output.stdout)?);
            }
            if start.elapsed() > PATIENCE {
                bail!(
                    "cannot reach the VM: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    pub(crate) fn wait_for_log(&self, source: &str, text: &str) -> Result<()> {
        let start = Instant::now();
        loop {
            match self.expect_log(source, text) {
                Err(e) if start.elapsed() > PATIENCE => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
                Ok(()) => return Ok(()),
            }
        }
    }

    pub(crate) fn expect_log(&self, source: &str, text: &str) -> Result<()> {
        let logs = self.expect_exit("reader", &["logs", source, "--tail", "10000"], 0)?;
        ensure!(
            logs.contains(text),
            "{text:?} is not in the {source} log:\n{logs}"
        );
        Ok(())
    }

    /// Returns what was printed.
    pub(crate) fn expect_exit(&self, identity: &str, args: &[&str], code: i32) -> Result<String> {
        let output = self.nokctl(identity, args)?;
        ensure!(
            output.status.code() == Some(code),
            "nokctl {args:?} as {identity}: {}, expected {code}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    pub(crate) fn nokctl(&self, identity: &str, args: &[&str]) -> Result<Output> {
        Command::new(self.nokctl)
            .current_dir(self.pki)
            .args(["--node", &format!("127.0.0.1:{}", self.port)])
            .args(["--ca", "ca.crt"])
            .args(["--cert", &format!("{identity}.crt")])
            .args(["--key", &format!("{identity}.key")])
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .context("run nokctl")
    }

    /// HTTP status, or `000` if there was no answer.
    fn curl(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("curl")
            .current_dir(self.pki)
            .args(["-sS", "--http2", "--noproxy", "*", "--max-time", "20"])
            .args(["--cacert", "ca.crt", "-o", "/dev/null"])
            .args(["-w", "%{http_code}"])
            .args(args)
            .arg(format!("https://127.0.0.1:{}/", self.port))
            .output()
            .context("run curl")?;
        Ok(String::from_utf8(output.stdout)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "\
STAGE              AT    +DELTA  DETAIL
kernel         0.000 s
init.start     0.412 s  +0.412 s
init.mounts    0.415 s  +0.003 s
state.done     0.880 s  +0.465 s  memory: no STATE partition
nokd.start     0.900 s  +0.020 s  0.1.0
api.open       0.910 s  +0.010 s  [::]:50443
config.loaded  0.920 s  +0.010 s  defaults
network.up     1.950 s  +1.030 s  eth0 10.0.2.15/24
time.sync      2.100 s  +0.150 s
booted 2026-12-09 10:00:01 UTC by the node clock, boot id 3f2a
";

    #[test]
    fn a_full_timeline_passes() {
        check_stages(GOOD).unwrap();
    }

    #[test]
    fn missing_or_misordered_stages_fail() {
        let missing = GOOD.replace("time.sync", "other");
        assert!(check_stages(&missing).is_err());
        let early = GOOD.replace("network.up     1.950", "network.up     0.100");
        assert!(check_stages(&early).is_err());
        let unsynchronized = GOOD.replace(
            "booted 2026-12-09 10:00:01 UTC by the node clock",
            "boot time unknown: the node clock is not synchronized",
        );
        assert!(check_stages(&unsynchronized).is_err());
    }
}
