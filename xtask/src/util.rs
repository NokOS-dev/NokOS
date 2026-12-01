//! Shared helpers: running commands, paths, verified downloads.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Runs a command, echoing it first, and fails on a non-zero exit.
pub fn run(mut cmd: Command) -> Result<()> {
    eprintln!("+ {}", render(&cmd));
    let status = cmd
        .status()
        .with_context(|| format!("failed to start {:?}", cmd.get_program()))?;
    if !status.success() {
        bail!("command failed with {status}: {}", render(&cmd));
    }
    Ok(())
}

/// Runs a command and returns its stdout; stderr is passed through.
pub fn output(mut cmd: Command) -> Result<String> {
    let out = cmd
        .stderr(std::process::Stdio::inherit())
        .output()
        .with_context(|| format!("failed to start {:?}", cmd.get_program()))?;
    if !out.status.success() {
        bail!("command failed with {}: {}", out.status, render(&cmd));
    }
    String::from_utf8(out.stdout).context("command output is not UTF-8")
}

/// Renders a command line for logs.
pub fn render(cmd: &Command) -> String {
    std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Cargo target directory (honours `CARGO_TARGET_DIR`).
pub fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"))
}

/// Download cache shared across runs: `NOK_CACHE_DIR`, else `~/.cache/nokos`.
pub fn cache_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("NOK_CACHE_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            let home = std::env::var_os("HOME").context("HOME is not set")?;
            PathBuf::from(home).join(".cache").join("nokos")
        }
    };
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

/// A file pinned by URL and SHA-256.
#[derive(Debug, Clone, Copy)]
pub struct Pinned {
    pub url: &'static str,
    pub sha256: &'static str,
    /// File name inside the cache directory.
    pub file: &'static str,
}

/// Returns the cached path of `pinned`, downloading and verifying it if needed.
pub fn fetch(pinned: &Pinned) -> Result<PathBuf> {
    let path = cache_dir()?.join(pinned.file);
    if path.exists() {
        if sha256(&path)? == pinned.sha256 {
            return Ok(path);
        }
        eprintln!(
            "cache: checksum mismatch for {}, downloading again",
            path.display()
        );
    }
    let partial = path.with_extension("partial");
    let mut curl = Command::new("curl");
    curl.args(["--proto", "=https", "-fsSL", "--retry", "3", "-o"])
        .arg(&partial)
        .arg(pinned.url);
    run(curl)?;
    let actual = sha256(&partial)?;
    if actual != pinned.sha256 {
        let _ = fs::remove_file(&partial);
        bail!(
            "checksum mismatch for {}: expected {}, got {actual}",
            pinned.url,
            pinned.sha256
        );
    }
    fs::rename(&partial, &path)?;
    Ok(path)
}

/// SHA-256 of a file via `sha256sum` (Linux) or `shasum -a 256` (macOS).
pub fn sha256(path: &Path) -> Result<String> {
    let mut cmd = if which("sha256sum") {
        Command::new("sha256sum")
    } else {
        let mut c = Command::new("shasum");
        c.args(["-a", "256"]);
        c
    };
    cmd.arg(path);
    let out = output(cmd)?;
    out.split_whitespace()
        .next()
        .map(str::to_owned)
        .context("empty checksum output")
}

pub fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|p| p.join(bin).is_file()))
        .unwrap_or(false)
}
