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

/// Makes new certificates in `dir`.
pub fn make_certificates(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    make_ca(dir, "ca");
    make_cert(dir, "ca", "node", "serverAuth", "IP:127.0.0.1");
    for role in ["reader", "operator"] {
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

    fn wait_for_version(&self) -> Result<String> {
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

    fn wait_for_log(&self, source: &str, text: &str) -> Result<()> {
        let start = Instant::now();
        loop {
            match self.expect_log(source, text) {
                Err(e) if start.elapsed() > PATIENCE => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
                Ok(()) => return Ok(()),
            }
        }
    }

    fn expect_log(&self, source: &str, text: &str) -> Result<()> {
        let logs = self.expect_exit("reader", &["logs", source, "--tail", "10000"], 0)?;
        ensure!(
            logs.contains(text),
            "{text:?} is not in the {source} log:\n{logs}"
        );
        Ok(())
    }

    /// Returns what was printed.
    fn expect_exit(&self, identity: &str, args: &[&str], code: i32) -> Result<String> {
        let output = self.nokctl(identity, args)?;
        ensure!(
            output.status.code() == Some(code),
            "nokctl {args:?} as {identity}: {}, expected {code}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    fn nokctl(&self, identity: &str, args: &[&str]) -> Result<Output> {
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
