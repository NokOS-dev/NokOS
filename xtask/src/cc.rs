//! C compiler for the musl targets. Only `ring` (TLS cryptography) needs one.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use crate::util;
use crate::vm::Arch;

/// Lets clang build ring without the C headers of the target system. Apple's
/// clang looks for musl's own headers unless `__musl__` is undefined.
const CFLAGS: &str = "-U__musl__ -ffreestanding -nostdlibinc -DRING_CORE_NOSTDLIBINC=1";

/// Sets the compiler for `arch`. Variables set by the caller win.
pub fn configure(cmd: &mut Command, arch: Arch) -> Result<()> {
    let name = variable("CC", arch);
    if std::env::var_os(&name).is_some() || has_musl_gcc(arch) {
        return Ok(());
    }
    if !util::which("clang") {
        anyhow::bail!("no C compiler for {}: install clang", arch.musl_target());
    }
    cmd.env(name, "clang").env(variable("CFLAGS", arch), CFLAGS);
    // Apple's ar leaves out the symbols of Linux object files.
    if cfg!(target_os = "macos") && std::env::var_os(variable("AR", arch)).is_none() {
        cmd.env(variable("AR", arch), llvm_ar()?);
    }
    Ok(())
}

fn variable(tool: &str, arch: Arch) -> String {
    format!("{tool}_{}", arch.musl_target().replace('-', "_"))
}

/// musl-gcc builds only for the machine it runs on.
fn has_musl_gcc(arch: Arch) -> bool {
    let native = arch.musl_target().starts_with(std::env::consts::ARCH);
    cfg!(target_os = "linux") && native && util::which("musl-gcc")
}

fn llvm_ar() -> Result<PathBuf> {
    let mut rustc = Command::new("rustc");
    rustc
        .current_dir(util::workspace_root())
        .args(["--print", "sysroot"]);
    let sysroot = util::output(rustc)?;
    let libs = Path::new(sysroot.trim()).join("lib/rustlib");
    std::fs::read_dir(&libs)
        .with_context(|| format!("read {}", libs.display()))?
        .flatten()
        .map(|e| e.path().join("bin/llvm-ar"))
        .find(|p| p.is_file())
        .context("llvm-ar not found. Run: rustup component add llvm-tools")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_are_named_after_the_target() {
        assert_eq!(variable("CC", Arch::X86_64), "CC_x86_64_unknown_linux_musl");
        assert_eq!(
            variable("AR", Arch::Aarch64),
            "AR_aarch64_unknown_linux_musl"
        );
    }
}
