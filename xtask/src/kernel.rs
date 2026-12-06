//! `cargo xtask kernel`: build the pinned LTS kernel from config fragments.
//!
//! Starts from tinyconfig, merges `kernel/base.config` and one hardware profile
//! (docs/plan.md §5.1), and fails if the final .config does not match the
//! fragments: Kconfig silently drops options whose dependencies are missing.
//! It also fails if anything is built as a module (ADR-015).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;

use crate::util::{self, Pinned};

const VERSION: &str = "6.18.66";

/// Hash from https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc.
pub const SOURCE: Pinned = Pinned {
    url: "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.66.tar.xz",
    sha256: "ec20b4abccab56c0656ae93aa869d650b3436edb6a88cf557b66fb44911811a9",
    file: "linux-6.18.66.tar.xz",
};

/// Hardware profile in `kernel/profiles/`.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Profile {
    #[value(name = "virt-x86_64")]
    VirtX86_64,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Profile::VirtX86_64 => "virt-x86_64",
        }
    }

    /// Value for the kernel's `ARCH` variable.
    fn kernel_arch(self) -> &'static str {
        match self {
            Profile::VirtX86_64 => "x86_64",
        }
    }

    /// Built boot image under a Cargo target directory.
    pub fn built_image(self, target: &Path) -> PathBuf {
        target.join("kernel").join(self.name()).join(self.image())
    }

    /// Boot image, relative to the kernel output directory.
    fn image(self) -> &'static str {
        match self {
            Profile::VirtX86_64 => "arch/x86/boot/bzImage",
        }
    }
}

pub fn run(profile: Profile, config_only: bool) -> Result<()> {
    if !cfg!(target_os = "linux") {
        bail!(
            "the kernel builds on Linux only. \
             Run it in the builder: cargo xtask builder run cargo xtask kernel"
        );
    }
    let root = util::workspace_root();
    let fragments = [
        root.join("kernel/base.config"),
        root.join("kernel/profiles")
            .join(format!("{}.config", profile.name())),
    ];
    let mut wanted = Options::new();
    for path in &fragments {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let options = parse(&text).with_context(|| format!("parse {}", path.display()))?;
        // A profile may override the base fragment.
        wanted.extend(options);
    }

    // The kernel build runs in another directory, so paths must be absolute.
    let work = std::path::absolute(util::target_dir().join("kernel"))?;
    let source = unpack(&work)?;
    let out = work.join(profile.name());
    fs::create_dir_all(&out)?;

    util::run(make(profile, &source, &out, &["tinyconfig"]))?;
    let mut merge = Command::new(source.join("scripts/kconfig/merge_config.sh"));
    merge
        .current_dir(&source)
        .args(["-m", "-O"])
        .arg(&out)
        .arg(out.join(".config"))
        .args(&fragments)
        .stdout(std::process::Stdio::null());
    util::run(merge)?;
    util::run(make(profile, &source, &out, &["olddefconfig"]))?;

    let config = out.join(".config");
    let text = fs::read_to_string(&config).with_context(|| format!("read {}", config.display()))?;
    let actual = parse(&text)?;
    let mut errors = mismatches(&wanted, &actual);
    errors.extend(modules(&actual));
    if !errors.is_empty() {
        bail!(
            "{} option(s) in the fragments did not reach {} \
             (check their dependencies in Kconfig):\n  {}",
            errors.len(),
            config.display(),
            errors.join("\n  ")
        );
    }
    println!("config OK: {} options checked", wanted.len());
    if config_only {
        return Ok(());
    }

    let jobs = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    util::run(make(
        profile,
        &source,
        &out,
        &[&format!("-j{jobs}"), "bzImage"],
    ))?;
    let image = profile.built_image(&std::path::absolute(util::target_dir())?);
    let size = fs::metadata(&image)
        .with_context(|| format!("stat {}", image.display()))?
        .len();
    println!("{} ({size} bytes)", image.display());
    Ok(())
}

/// License files of the pinned source, relative to its top directory.
pub const LICENSE_FILES: &[&str] = &[
    "COPYING",
    "LICENSES/preferred/GPL-2.0",
    "LICENSES/exceptions/Linux-syscall-note",
];

/// Extracts only [`LICENSE_FILES`] of the pinned source into `dir` and returns
/// the top directory they are in.
pub fn licenses(dir: &Path) -> Result<PathBuf> {
    let tarball = util::fetch(&SOURCE)?;
    let top = format!("linux-{VERSION}");
    fs::create_dir_all(dir)?;
    let mut tar = Command::new("tar");
    tar.arg("-xf").arg(&tarball).arg("-C").arg(dir);
    tar.args(LICENSE_FILES.iter().map(|f| format!("{top}/{f}")));
    util::run(tar)?;
    Ok(dir.join(top))
}

/// Unpacks the verified source once and returns its directory.
fn unpack(work: &Path) -> Result<PathBuf> {
    let tarball = util::fetch(&SOURCE)?;
    let source = work.join(format!("linux-{VERSION}"));
    // Keyed by hash, and written last: an interrupted unpack is not reused.
    let stamp = work.join(format!("linux-{VERSION}.sha256"));
    if fs::read_to_string(&stamp).is_ok_and(|s| s == SOURCE.sha256) {
        return Ok(source);
    }
    fs::create_dir_all(work)?;
    let mut tar = Command::new("tar");
    tar.arg("-xf").arg(&tarball).arg("-C").arg(work);
    util::run(tar)?;
    fs::write(&stamp, SOURCE.sha256)?;
    Ok(source)
}

/// `make` for the kernel tree. `CROSS_COMPILE` is inherited from the
/// environment; the build identity is fixed so builds are reproducible.
fn make(profile: Profile, source: &Path, out: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("make");
    cmd.arg("-s")
        .arg("-C")
        .arg(source)
        .arg(format!("O={}", out.display()))
        .arg(format!("ARCH={}", profile.kernel_arch()))
        .args(args)
        .env("KBUILD_BUILD_TIMESTAMP", "1970-01-01T00:00:00Z")
        .env("KBUILD_BUILD_USER", "nokos")
        .env("KBUILD_BUILD_HOST", "builder")
        .env("KBUILD_BUILD_VERSION", "1");
    cmd
}

/// Option name to value; `None` means "is not set".
type Options = BTreeMap<String, Option<String>>;

/// Parses a fragment or a full .config. A line that is neither an option nor a
/// comment is an error, so a typo cannot drop an option unnoticed.
fn parse(text: &str) -> Result<Options> {
    let mut options = Options::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end();
        let (name, value) = if let Some(comment) = line.strip_prefix('#') {
            match comment.trim().strip_suffix(" is not set") {
                Some(name) if name.starts_with("CONFIG_") => (name, None),
                _ => continue,
            }
        } else if line.is_empty() {
            continue;
        } else {
            match line.split_once('=') {
                Some((name, value)) if name.starts_with("CONFIG_") => (name, Some(value)),
                _ => bail!("line {}: not a kernel option: {line:?}", i + 1),
            }
        };
        if options
            .insert(name.to_owned(), value.map(str::to_owned))
            .is_some()
        {
            bail!("line {}: {name} is set twice", i + 1);
        }
    }
    Ok(options)
}

/// Options whose final value differs from what the fragments ask for.
fn mismatches(wanted: &Options, actual: &Options) -> Vec<String> {
    let mut out = Vec::new();
    for (name, want) in wanted {
        // An option hidden by its dependencies is absent, which also means off.
        let got = actual.get(name).and_then(Option::as_deref);
        // `=n` is another way to write "is not set".
        let want = want.as_deref().filter(|v| *v != "n");
        if want != got {
            out.push(format!(
                "{name}: wanted {}, got {}",
                want.unwrap_or("not set"),
                got.unwrap_or("not set")
            ));
        }
    }
    out
}

/// The kernel is monolithic (docs/plan.md §5.1, ADR-015): every feature is
/// built in. Kconfig may pick `=m` for an option nobody asked for.
fn modules(actual: &Options) -> Vec<String> {
    actual
        .iter()
        .filter(|(name, value)| {
            value.as_deref() == Some("m")
                || (name.as_str() == "CONFIG_MODULES" && value.as_deref() == Some("y"))
        })
        .map(|(name, value)| {
            format!(
                "{name}={}: modules are not allowed, build it in (=y) or leave it out",
                value.as_deref().unwrap_or_default()
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(fragment: &str, config: &str) -> Vec<String> {
        mismatches(&parse(fragment).unwrap(), &parse(config).unwrap())
    }

    #[test]
    fn matching_config_passes() {
        let fragment = "# Base\n\nCONFIG_A=y\nCONFIG_N=64\n# CONFIG_B is not set\n";
        let config = "CONFIG_A=y\nCONFIG_N=64\n# CONFIG_B is not set\nCONFIG_OTHER=y\n";
        assert!(check(fragment, config).is_empty());
    }

    #[test]
    fn dropped_option_is_reported() {
        assert_eq!(check("CONFIG_A=y", ""), ["CONFIG_A: wanted y, got not set"]);
        assert_eq!(
            check("CONFIG_A=y", "# CONFIG_A is not set"),
            ["CONFIG_A: wanted y, got not set"]
        );
    }

    #[test]
    fn changed_value_is_reported() {
        assert_eq!(
            check("CONFIG_N=64", "CONFIG_N=2"),
            ["CONFIG_N: wanted 64, got 2"]
        );
    }

    #[test]
    fn disabled_option_must_stay_off() {
        for fragment in ["# CONFIG_A is not set", "CONFIG_A=n"] {
            assert!(check(fragment, "").is_empty());
            assert!(check(fragment, "# CONFIG_A is not set").is_empty());
            assert_eq!(
                check(fragment, "CONFIG_A=y"),
                ["CONFIG_A: wanted not set, got y"]
            );
        }
    }

    #[test]
    fn modules_are_rejected() {
        let config = parse("CONFIG_A=y\n# CONFIG_MODULES is not set\nCONFIG_S=\"m\"\n").unwrap();
        assert!(modules(&config).is_empty());
        let config = parse("CONFIG_MODULES=y\nCONFIG_A=m\nCONFIG_B=y\n").unwrap();
        let errors = modules(&config);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with("CONFIG_A=m"), "{errors:?}");
        assert!(errors[1].starts_with("CONFIG_MODULES=y"), "{errors:?}");
    }

    #[test]
    fn repository_fragments_build_in_everything() {
        let dir = util::workspace_root().join("kernel");
        for path in ["base.config", "profiles/virt-x86_64.config"] {
            let text = fs::read_to_string(dir.join(path)).unwrap();
            assert!(modules(&parse(&text).unwrap()).is_empty(), "{path}");
        }
    }

    #[test]
    fn option_name_prefix_does_not_match() {
        assert_eq!(check("CONFIG_A=y", "CONFIG_AB=y").len(), 1);
    }

    #[test]
    fn typos_and_duplicates_are_rejected() {
        assert!(parse("CONFG_A=y").is_err());
        assert!(parse("CONFIG_A").is_err());
        assert!(parse("CONFIG_A=y\n# CONFIG_A is not set").is_err());
    }

    #[test]
    fn repository_fragments_parse() {
        let dir = util::workspace_root().join("kernel");
        for path in ["base.config", "profiles/virt-x86_64.config"] {
            let text = fs::read_to_string(dir.join(path)).unwrap();
            assert!(!parse(&text).unwrap().is_empty(), "{path}");
        }
    }

    #[test]
    fn source_pin_matches_version() {
        assert_eq!(SOURCE.file, format!("linux-{VERSION}.tar.xz"));
        assert!(SOURCE.url.ends_with(SOURCE.file));
    }
}
