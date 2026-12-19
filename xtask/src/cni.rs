//! `cargo xtask cni`: the CNI plugins in the root filesystem (WBS 3.6, #99,
//! #94 decision 4).
//!
//! Downloads the pinned release of containernetworking/plugins once into the
//! cache (`NOK_CACHE_DIR`), checks its SHA-256, and keeps `bridge`,
//! `host-local`, `portmap` and the license in `target/cni/<arch>`. The root
//! filesystem has no libc, so every plugin must be statically linked. Runs
//! outside the builder, so that the runner's cache keeps the download.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::util::{self, Pinned};
use crate::vm::Arch;

pub const VERSION: &str = "v1.10.0";
/// Into `/usr/libexec/cni`. flannel calls bridge, host-local and portmap;
/// loopback is done by nokd itself.
pub const PLUGINS: &[&str] = &["bridge", "host-local", "portmap"];
pub const LICENSE: &str = "LICENSE";

fn pinned(arch: Arch) -> Pinned {
    match arch {
        Arch::X86_64 => Pinned {
            url: "https://github.com/containernetworking/plugins/releases/download/v1.10.0/cni-plugins-linux-amd64-v1.10.0.tgz",
            sha256: "ce8603d6a1bd448efba5bd6dc44f38dce349f821aa57e1bb354b52628ebf1853",
            file: "cni-plugins-linux-amd64-v1.10.0.tgz",
        },
        Arch::Aarch64 => Pinned {
            url: "https://github.com/containernetworking/plugins/releases/download/v1.10.0/cni-plugins-linux-arm64-v1.10.0.tgz",
            sha256: "4f25d7f136be368746185fba6557d799cf3e1890f7556d450744ea20d300d68c",
            file: "cni-plugins-linux-arm64-v1.10.0.tgz",
        },
    }
}

/// Where the plugins go; `NOK_CNI` overrides it.
pub fn dir() -> PathBuf {
    std::env::var_os("NOK_CNI")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::workspace_root().join("target").join("cni"))
}

pub fn run(arch: Arch) -> Result<()> {
    let archive = util::fetch(&pinned(arch))?;
    let out = dir().join(arch.name());
    let unpacked = dir().join(format!("{}.unpacked", arch.name()));
    for d in [&out, &unpacked] {
        if d.exists() {
            fs::remove_dir_all(d).with_context(|| format!("remove {}", d.display()))?;
        }
        fs::create_dir_all(d)?;
    }
    let mut tar = Command::new("tar");
    tar.arg("-xzf").arg(&archive).arg("-C").arg(&unpacked);
    util::run(tar)?;
    for name in PLUGINS.iter().chain([&LICENSE]) {
        let from = unpacked.join(name);
        fs::copy(&from, out.join(name))
            .with_context(|| format!("{name} is not in {}", archive.display()))?;
    }
    fs::remove_dir_all(&unpacked)?;
    for name in PLUGINS {
        let path = out.join(name);
        let bytes = fs::read(&path)?;
        if !is_static_elf(&bytes)? {
            bail!(
                "{} is dynamically linked; NokOS has no libc",
                path.display()
            );
        }
    }
    println!("{} (CNI plugins {VERSION})", out.display());
    Ok(())
}

/// The plugins for `arch` (`uname -m` name), as (name, contents), with the
/// license last.
pub fn files(arch: &str) -> Result<Vec<(&'static str, Vec<u8>)>> {
    let dir = dir().join(arch);
    PLUGINS
        .iter()
        .chain([&LICENSE])
        .map(|name| {
            let path = dir.join(name);
            let data = fs::read(&path).with_context(|| {
                format!(
                    "read {}; get the plugins with `cargo xtask cni`",
                    path.display()
                )
            })?;
            Ok((*name, data))
        })
        .collect()
}

/// Whether a 64-bit little-endian ELF file has no program interpreter
/// (`PT_INTERP`), that is, needs no dynamic loader.
pub(crate) fn is_static_elf(bytes: &[u8]) -> Result<bool> {
    const PT_INTERP: u32 = 3;
    let field = |at: usize, len: usize| -> Result<u64> {
        let b = bytes.get(at..at + len).context("ELF file too short")?;
        Ok(b.iter()
            .rev()
            .fold(0, |n, byte| (n << 8) | u64::from(*byte)))
    };
    if bytes.get(..4) != Some(b"\x7fELF".as_slice())
        || bytes.get(4) != Some(&2)
        || bytes.get(5) != Some(&1)
    {
        bail!("not a 64-bit little-endian ELF file");
    }
    let phoff = usize::try_from(field(0x20, 8)?)?;
    let phentsize = usize::try_from(field(0x36, 2)?)?;
    let phnum = usize::try_from(field(0x38, 2)?)?;
    for i in 0..phnum {
        let entry = phoff + i * phentsize;
        if field(entry, 4)? == u64::from(PT_INTERP) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ELF header with program headers of `types`.
    fn elf(types: &[u32]) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        b[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        b[0x38..0x3a].copy_from_slice(&(types.len() as u16).to_le_bytes());
        for t in types {
            let mut ph = vec![0u8; 56];
            ph[..4].copy_from_slice(&t.to_le_bytes());
            b.extend(ph);
        }
        b
    }

    #[test]
    fn interpreter_means_dynamic() {
        assert!(is_static_elf(&elf(&[1, 1, 4])).unwrap());
        assert!(!is_static_elf(&elf(&[6, 3, 1])).unwrap());
    }

    #[test]
    fn broken_files_are_errors() {
        assert!(is_static_elf(b"#!/bin/sh\n").is_err());
        let mut short = elf(&[1]);
        short.truncate(66);
        assert!(is_static_elf(&short).is_err());
    }

    #[test]
    fn both_architectures_are_pinned() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let p = pinned(arch);
            assert_eq!(p.sha256.len(), 64);
            assert!(p.url.ends_with(p.file) && p.url.contains(VERSION));
        }
    }
}
