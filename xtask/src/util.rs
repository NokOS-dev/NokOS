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

/// Fails with a helpful message unless `/dev/kvm` is usable.
pub fn require_kvm(what: &str) -> Result<()> {
    if fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_err()
    {
        bail!(
            "{what} needs KVM (/dev/kvm is missing or not accessible). \
             Run it on the self-hosted runner via .github/workflows/kvm.yml"
        );
    }
    Ok(())
}

/// Standard base64 (RFC 4648) with padding.
pub fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(TABLE[((n >> (18 - 6 * i)) & 0x3f) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Random lowercase alphanumeric string from the OS RNG.
pub fn random_alnum(len: usize) -> Result<String> {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = vec![0u8; len * 2];
    std::io::Read::read_exact(&mut fs::File::open("/dev/urandom")?, &mut bytes)?;
    // 36 does not divide 256; reject values >= 252 to avoid modulo bias.
    let s: String = bytes
        .iter()
        .filter(|&&b| b < 252)
        .take(len)
        .map(|&b| char::from(CHARS[usize::from(b) % CHARS.len()]))
        .collect();
    if s.len() < len {
        bail!("not enough random bytes");
    }
    Ok(s)
}

/// Replaces `@@KEY@@` placeholders and fails if any remain.
pub fn render_template(template: &str, vars: &[(&str, &str)]) -> Result<String> {
    let mut out = template.to_owned();
    for (key, value) in vars {
        out = out.replace(&format!("@@{key}@@"), value);
    }
    if let Some(pos) = out.find("@@") {
        let rest = &out[pos..];
        let end = rest
            .get(2..)
            .and_then(|r| r.find("@@"))
            .map_or(rest.len(), |e| e + 4);
        bail!("unreplaced placeholder {}", &rest[..end.min(rest.len())]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        let cases = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (input, expected) in cases {
            assert_eq!(base64(input.as_bytes()), expected, "input {input:?}");
        }
    }

    #[test]
    fn template_replaces_and_rejects_leftovers() {
        let out = render_template("a=@@A@@ b=@@B@@", &[("A", "1"), ("B", "2")]).unwrap();
        assert_eq!(out, "a=1 b=2");
        let err = render_template("x=@@MISSING@@", &[]).unwrap_err();
        assert!(err.to_string().contains("@@MISSING@@"), "{err}");
    }

    #[test]
    fn random_alnum_has_requested_length_and_charset() {
        let s = random_alnum(16).unwrap();
        assert_eq!(s.len(), 16);
        assert!(
            s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        );
    }
}
