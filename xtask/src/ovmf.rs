//! UEFI firmware (OVMF) for disk boots in VM tests (ADR-015).
//!
//! The builder image holds a pinned OVMF in `/opt/ovmf`. `cargo xtask ovmf`,
//! run in the builder, copies it to `target/ovmf` so that QEMU outside the
//! builder boots with the same firmware. It is never part of the OS image.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::util;

const IN_BUILDER: &str = "/opt/ovmf";
/// Firmware code, mapped read-only.
pub const CODE: &str = "OVMF_CODE_4M.fd";
/// Template of the variable store; each VM gets a writable copy.
pub const VARS: &str = "OVMF_VARS_4M.fd";

/// Where the copies go; `NOK_OVMF` overrides it.
pub fn dir() -> PathBuf {
    std::env::var_os("NOK_OVMF")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::workspace_root().join("target").join("ovmf"))
}

pub fn copy() -> Result<()> {
    let from = Path::new(IN_BUILDER);
    if !from.is_dir() {
        bail!(
            "{IN_BUILDER} not found; run this in the builder: `cargo xtask builder run cargo xtask ovmf`"
        );
    }
    let to = dir();
    fs::create_dir_all(&to)?;
    for entry in fs::read_dir(from)? {
        let file = entry?.path();
        if let Some(name) = file.file_name() {
            let target = to.join(name);
            fs::copy(&file, &target)
                .with_context(|| format!("copy {} to {}", file.display(), target.display()))?;
        }
    }
    println!("{}", to.display());
    Ok(())
}

/// The firmware code and the variable store template.
pub fn files() -> Result<(PathBuf, PathBuf)> {
    let dir = dir();
    let (code, vars) = (dir.join(CODE), dir.join(VARS));
    for path in [&code, &vars] {
        if !path.is_file() {
            bail!(
                "{} not found; get OVMF with `cargo xtask builder run cargo xtask ovmf`",
                path.display()
            );
        }
    }
    Ok((code, vars))
}
