//! `cargo xtask fuzz`: the fuzz targets of fuzz/ (WBS 2.7, #77).
//!
//! Runs in the fuzzing image (`cargo xtask builder run --fuzz ...`), which
//! has the nightly of fuzz/rust-toolchain.toml and cargo-fuzz. Everything it
//! writes is under target/fuzz/:
//!
//! | Path | What |
//! |---|---|
//! | `seeds/<target>/` | starting corpus, made by fuzz/examples/seeds.rs |
//! | `corpus/<target>/` | corpus kept between runs (CI saves it) |
//! | `logs/<target>.log` | libFuzzer output |
//! | `summary.md` | one line per target |
//!
//! Inputs that crash land in fuzz/artifacts/<target>/ (cargo-fuzz).

use std::fmt::Write as _;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::Subcommand;

use crate::util::{output, render, run, workspace_root};

/// Targets that run side by side; a lane runs its targets one after another
/// and splits the time between them. Six image parsers get a lane each (the
/// Phase 2 criterion: 24 hours each over four runs), the rest share one.
pub const LANES: &[&[&str]] = &[
    &["reference"],
    &["manifest"],
    &["config"],
    &["registry_auth"],
    &["tar_header"],
    &["unpack"],
    &[
        "init_proto",
        "cgroup_stats",
        "machine_config",
        "cri_log",
        "cni_config",
        "cni_result",
        "spdy_frame",
        "cri_container",
        "cri_sandbox",
        "cri_resources",
    ],
];

/// Memory one fuzzer may use (ASan included); seven run at once.
const RSS_LIMIT_MB: u32 = 1024;
/// Slowest input allowed before libFuzzer reports a timeout, in seconds.
const INPUT_TIMEOUT: u32 = 30;

#[derive(Debug, Subcommand)]
pub enum FuzzCmd {
    /// Build every target and the starting corpus.
    Build,
    /// Fuzz the targets side by side (all lanes, or the targets given, each
    /// in a lane of its own) and fail if any input crashes.
    Run {
        /// Wall time of the whole run; a lane splits it between its targets.
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        /// Targets to fuzz; all of them by default.
        targets: Vec<String>,
    },
    /// Shrink the kept corpus of each target to the inputs that matter.
    Cmin {
        /// Targets; all of them by default.
        targets: Vec<String>,
    },
}

pub fn run_cmd(cmd: FuzzCmd) -> Result<()> {
    match cmd {
        FuzzCmd::Build => build(),
        FuzzCmd::Run { seconds, targets } => fuzz(&lanes(&targets)?, seconds),
        FuzzCmd::Cmin { targets } => {
            for target in lanes(&targets)?.concat() {
                cmin(&target)?;
            }
            Ok(())
        }
    }
}

fn all_targets() -> impl Iterator<Item = &'static str> {
    LANES.iter().flat_map(|lane| lane.iter().copied())
}

/// The lanes for `targets`: [`LANES`] if none are given.
fn lanes(targets: &[String]) -> Result<Vec<Vec<String>>> {
    if targets.is_empty() {
        return Ok(LANES
            .iter()
            .map(|lane| lane.iter().map(|t| t.to_string()).collect())
            .collect());
    }
    for target in targets {
        if !all_targets().any(|t| t == target) {
            bail!(
                "unknown fuzz target {target:?}; targets: {}",
                all_targets().collect::<Vec<_>>().join(", ")
            );
        }
    }
    Ok(targets.iter().map(|t| vec![t.clone()]).collect())
}

/// Longest input tried: whole layers are larger than documents.
fn max_len(target: &str) -> u32 {
    match target {
        "unpack" => 1 << 20,
        _ => 64 << 10,
    }
}

fn out_dir() -> PathBuf {
    workspace_root().join("target").join("fuzz")
}

/// The toolchain fuzz/rust-toolchain.toml pins.
fn toolchain(root: &Path) -> Result<String> {
    let path = root.join("fuzz/rust-toolchain.toml");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    channel(&text).with_context(|| format!("no channel in {}", path.display()))
}

fn channel(toml: &str) -> Option<String> {
    toml.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "channel").then(|| value.trim().trim_matches('"').to_owned())
    })
}

/// `cargo` on the pinned nightly. The variables cargo set for xtask would
/// otherwise point the child at the stable toolchain.
fn cargo(root: &Path) -> Result<Command> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .env("RUSTUP_TOOLCHAIN", toolchain(root)?)
        .env("CARGO_TARGET_DIR", out_dir().join("build"))
        .env("NOK_FUZZ_SCRATCH", out_dir().join("scratch"));
    for var in ["CARGO", "RUSTC", "RUSTDOC", "RUSTC_WRAPPER"] {
        cmd.env_remove(var);
    }
    Ok(cmd)
}

/// `cargo fuzz <sub>` for the host triple of the nightly. Without
/// `--target`, cargo-fuzz uses the triple it was itself built for, which is
/// musl for prebuilt binaries, and ASan does not work with static libc.
fn cargo_fuzz(root: &Path, sub: &str) -> Result<Command> {
    let mut rustc = Command::new("rustc");
    rustc.env("RUSTUP_TOOLCHAIN", toolchain(root)?).arg("-vV");
    let host = host_triple(&output(rustc)?).context("no host in rustc -vV")?;
    let mut cmd = cargo(root)?;
    cmd.args(["fuzz", sub, "--fuzz-dir", "fuzz", "--target", &host]);
    Ok(cmd)
}

fn host_triple(rustc_version: &str) -> Option<String> {
    rustc_version
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(|h| h.trim().to_owned())
}

fn build() -> Result<()> {
    let root = workspace_root();
    run(cargo_fuzz(&root, "build")?)?;
    seeds(&root)
}

/// Writes the starting corpus to target/fuzz/seeds.
fn seeds(root: &Path) -> Result<()> {
    let dir = out_dir().join("seeds");
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    let mut cmd = cargo(root)?;
    cmd.args([
        "run",
        "--quiet",
        "--locked",
        "--manifest-path",
        "fuzz/Cargo.toml",
        "--example",
        "seeds",
        "--",
    ])
    .arg(&dir);
    run(cmd)
}

/// libFuzzer flags shared by `run` and `cmin`.
fn libfuzzer_flags(target: &str) -> Vec<String> {
    vec![
        format!("-rss_limit_mb={RSS_LIMIT_MB}"),
        format!("-max_len={}", max_len(target)),
        format!("-timeout={INPUT_TIMEOUT}"),
    ]
}

#[derive(Debug)]
struct Outcome {
    target: String,
    seconds: u64,
    ok: bool,
    /// The last status line of libFuzzer (`#n DONE cov: ...`).
    status: String,
}

fn fuzz(lanes: &[Vec<String>], seconds: u64) -> Result<()> {
    build()?;
    let out = out_dir();
    fs::create_dir_all(out.join("logs"))?;
    let outcomes: Vec<Result<Outcome>> = std::thread::scope(|s| {
        let handles: Vec<_> = lanes
            .iter()
            .map(|lane| {
                let share = (seconds / lane.len() as u64).max(1);
                s.spawn(move || {
                    lane.iter()
                        .map(|target| fuzz_one(target, share))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| {
                h.join()
                    .unwrap_or_else(|_| vec![Err(anyhow::anyhow!("a lane thread panicked"))])
            })
            .collect()
    });
    let mut outcomes = outcomes.into_iter().collect::<Result<Vec<_>>>()?;
    outcomes.sort_by(|a, b| a.target.cmp(&b.target));
    let table = summary(&outcomes);
    print!("{table}");
    fs::write(out.join("summary.md"), &table)?;
    let failed: Vec<_> = outcomes
        .iter()
        .filter(|o| !o.ok)
        .map(|o| o.target.as_str())
        .collect();
    if !failed.is_empty() {
        bail!(
            "fuzzing failed: {}; inputs in fuzz/artifacts/, logs in target/fuzz/logs/",
            failed.join(", ")
        );
    }
    Ok(())
}

fn fuzz_one(target: &str, seconds: u64) -> Result<Outcome> {
    let root = workspace_root();
    let out = out_dir();
    let corpus = out.join("corpus").join(target);
    fs::create_dir_all(&corpus)?;
    fs::create_dir_all(out.join("scratch"))?;
    let log_path = out.join("logs").join(format!("{target}.log"));
    let log = File::create(&log_path)?;
    let mut cmd = cargo_fuzz(&root, "run")?;
    cmd.arg(target)
        .arg(&corpus)
        .arg(out.join("seeds").join(target))
        .arg("--")
        .arg(format!("-max_total_time={seconds}"))
        .args(libfuzzer_flags(target))
        .arg("-print_final_stats=1")
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    eprintln!("+ {} > {}", render(&cmd), log_path.display());
    let status = cmd
        .status()
        .with_context(|| format!("starting the fuzzer for {target}"))?;
    let text = fs::read_to_string(&log_path).unwrap_or_default();
    if !status.success() {
        let tail: Vec<_> = text.lines().rev().take(40).collect();
        eprintln!("--- {target} failed ({status}), end of its log:");
        for line in tail.into_iter().rev() {
            eprintln!("{line}");
        }
    }
    Ok(Outcome {
        target: target.to_owned(),
        seconds,
        ok: status.success(),
        status: last_status(&text),
    })
}

/// The last `#<runs> ...` line libFuzzer printed.
fn last_status(log: &str) -> String {
    log.lines()
        .rev()
        .find(|l| l.starts_with('#') && l.contains("cov:"))
        .unwrap_or("")
        .trim()
        .to_owned()
}

fn summary(outcomes: &[Outcome]) -> String {
    let mut out = String::from("| target | seconds | result | last status |\n|---|---|---|---|\n");
    for o in outcomes {
        let result = if o.ok { "ok" } else { "**FAILED**" };
        let _ = writeln!(
            out,
            "| {} | {} | {} | `{}` |",
            o.target, o.seconds, result, o.status
        );
    }
    out
}

fn cmin(target: &str) -> Result<()> {
    let root = workspace_root();
    let corpus = out_dir().join("corpus").join(target);
    let empty = fs::read_dir(&corpus).map_or(true, |mut d| d.next().is_none());
    if empty {
        eprintln!("{target}: no corpus to shrink");
        return Ok(());
    }
    let mut cmd = cargo_fuzz(&root, "cmin")?;
    cmd.arg(target)
        .arg(&corpus)
        .arg("--")
        .args(libfuzzer_flags(target));
    run(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_target_is_in_fuzz_cargo_toml_once() {
        let manifest = fs::read_to_string(workspace_root().join("fuzz/Cargo.toml")).unwrap();
        let bins: Vec<_> = manifest
            .lines()
            .filter_map(|l| l.strip_prefix("name = \""))
            .filter_map(|l| l.strip_suffix('"'))
            .filter(|name| *name != "nok-fuzz")
            .collect();
        let mut lanes: Vec<_> = all_targets().collect();
        let mut bins_sorted = bins.clone();
        lanes.sort_unstable();
        bins_sorted.sort_unstable();
        assert_eq!(lanes, bins_sorted);
        lanes.dedup();
        assert_eq!(lanes.len(), bins.len());
    }

    #[test]
    fn lanes_split_time_and_check_names() {
        assert_eq!(lanes(&[]).unwrap().len(), LANES.len());
        let one = lanes(&["unpack".into(), "reference".into()]).unwrap();
        assert_eq!(
            one,
            [vec!["unpack".to_owned()], vec!["reference".to_owned()]]
        );
        assert!(lanes(&["nope".into()]).is_err());
    }

    #[test]
    fn channel_is_read_from_the_toolchain_file() {
        let text = "[toolchain]\nchannel = \"nightly-2026-12-01\"\nprofile = \"minimal\"\n";
        assert_eq!(channel(text).as_deref(), Some("nightly-2026-12-01"));
        assert!(
            toolchain(&workspace_root())
                .unwrap()
                .starts_with("nightly-")
        );
    }

    #[test]
    fn host_triple_from_rustc() {
        let text = "rustc 1.102.0-nightly\nbinary: rustc\nhost: x86_64-unknown-linux-gnu\nrelease: 1.102.0\n";
        assert_eq!(
            host_triple(text).as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(host_triple("rustc 1.0\n"), None);
    }

    #[test]
    fn status_line_and_summary() {
        let log = "INFO: seed\n#2 INITED cov: 10 ft: 11 corp: 1/1b\n#900 DONE   cov: 52 ft: 80 corp: 9/1Kb\nstat::number_of_executed_units: 900\n";
        assert_eq!(last_status(log), "#900 DONE   cov: 52 ft: 80 corp: 9/1Kb");
        let table = summary(&[Outcome {
            target: "manifest".into(),
            seconds: 60,
            ok: false,
            status: String::new(),
        }]);
        assert!(table.contains("| manifest | 60 | **FAILED** |"), "{table}");
    }
}
