//! e2fsprogs for the STATE partition (ADR-014).
//!
//! The builder image builds mke2fs, e2fsck and resize2fs as static musl
//! programs in `/opt/e2fsprogs/<arch>`, with the source and notices in
//! `/opt/e2fsprogs/src`. `cargo xtask e2fsprogs`, run in the builder, copies
//! them to `target/e2fsprogs` so that commands outside the builder can use them.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::util;

const IN_BUILDER: &str = "/opt/e2fsprogs";
pub const PROGRAMS: &[&str] = &["mke2fs", "e2fsck", "resize2fs"];

/// Where the copies go; `NOK_E2FSPROGS` overrides it.
pub fn dir() -> PathBuf {
    std::env::var_os("NOK_E2FSPROGS")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::workspace_root().join("target").join("e2fsprogs"))
}

pub fn copy() -> Result<()> {
    let from = Path::new(IN_BUILDER);
    if !from.is_dir() {
        anyhow::bail!(
            "{IN_BUILDER} not found; run this in the builder: \
             `cargo xtask builder run cargo xtask e2fsprogs`"
        );
    }
    let to = dir();
    for entry in fs::read_dir(from)? {
        let sub = entry?.path();
        let Some(name) = sub.file_name() else {
            continue;
        };
        fs::create_dir_all(to.join(name))?;
        for file in fs::read_dir(&sub)? {
            let file = file?.path();
            if let Some(file_name) = file.file_name() {
                let target = to.join(name).join(file_name);
                fs::copy(&file, &target)
                    .with_context(|| format!("copy {} to {}", file.display(), target.display()))?;
            }
        }
    }
    println!("{}", to.display());
    Ok(())
}

/// The programs for `arch` (`uname -m` name), as (name, contents).
pub fn programs(arch: &str) -> Result<Vec<(&'static str, Vec<u8>)>> {
    let dir = dir().join(arch);
    PROGRAMS
        .iter()
        .map(|name| {
            let path = dir.join(name);
            let data = fs::read(&path).with_context(|| {
                format!(
                    "read {}; get e2fsprogs with \
                     `cargo xtask builder run cargo xtask e2fsprogs`",
                    path.display()
                )
            })?;
            Ok((*name, data))
        })
        .collect()
}
