//! `cargo xtask test boot-loop`: boots the disk image many times (WBS 1.13,
//! Phase 1 gate G1 "100 boots without a failure").
//!
//! Each round starts a new QEMU with UEFI firmware on one qcow2 overlay of the
//! disk image, so the STATE partition carries over from round to round. A
//! round passes when the console shows the root, `/var` on the disk, and the
//! boot stages of nokd up to the first time synchronization (WBS 1.12). QEMU
//! is then killed, like a power cut, at a different moment each round. After
//! the rounds the disk grows once and a few more rounds follow.
//!
//! At the end the STATE partition is copied out of the overlay and checked
//! with `e2fsck -fn`; its UUID must be the one of round 1, so it was never
//! formatted again. Every round is written to a CSV file, the times of the
//! boot stages to a summary with p50, p95, p99 and the maximum (round 1 apart,
//! as the measuring rules of docs/plan.md §3 ask).

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use nok_state::gpt;

use crate::test_vm::{self, DiskImage};
use crate::vm::{self, Arch, DirectBoot};
use crate::{disk, e2fsprogs, ovmf, rootfs, test_ntp, util};

/// Boot stages logged by nokd, in boot order.
const STAGES: &[&str] = &[
    "init.start",
    "init.mounts",
    "state.done",
    "nokd.start",
    "config.loaded",
    "network.up",
    "time.sync",
];

const START: &[&str] = &["started as pid 1", "root is erofs (ro)"];
const VAR_FIRST: &[&str] = &[
    "formatting /dev/",
    "formatted /dev/",
    "mounted on /var",
    "/var is on the STATE partition",
];
const VAR_AGAIN: &[&str] = &[
    "checked /dev/",
    "mounted on /var",
    "/var is on the STATE partition",
];
/// The partition grows in the table, the machine reboots, the filesystem grows.
const VAR_GROWN: &[&str] = &[
    "reboot needed",
    "rebooting to use the grown STATE partition",
    "started as pid 1",
    "root is erofs (ro)",
    "checked /dev/",
    "mounted on /var",
    "filesystem grown from 64 MiB to 128 MiB",
    "/var is on the STATE partition",
];
/// nokd up to the first time synchronization, with `/var` on the disk.
const NOKD: &[&str] = &[
    "nokd started",
    "(disk), recorded by nok-init",
    "boot stage network.up at",
    "boot stage time.sync at",
];
/// Never on the console, besides [`test_vm::FORBIDDEN`].
const NEVER: &[&str] = &["/var is in memory", "could not be fixed"];

/// The time server of the test instead of the public default, so that the
/// result does not depend on the internet. Uses the real configuration drive
/// path (WBS 1.5).
const CONFIG: &str = "version: 1\ntime:\n  servers: [\"10.0.2.2:@NTP@\"]\n";
/// Longest pause before the power cut; it changes with the round.
const MAX_CUT_DELAY_MS: u64 = 2000;
const POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub count: u32,
    /// After `count` rounds the disk grows and this many more follow.
    pub grown_rounds: u32,
    pub timeout: Duration,
    /// Keep the firmware variables from round to round instead of starting
    /// each round with new ones. OVMF's variable store fills up after about
    /// 63 boots and then stalls for over a minute while it is cleaned up, so
    /// rounds 64 and 65 fail with it.
    pub keep_vars: bool,
}

/// What a round expects of the STATE partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Formats it.
    First,
    /// Checks and mounts it.
    Again,
    /// Grows it over one reboot inside the VM.
    Grown,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::First => "first",
            Kind::Again => "again",
            Kind::Grown => "grown",
        }
    }

    fn expected(self) -> [&'static [&'static str]; 3] {
        let var = match self {
            Kind::First => VAR_FIRST,
            Kind::Again => VAR_AGAIN,
            Kind::Grown => VAR_GROWN,
        };
        [START, var, NOKD]
    }
}

/// One round.
#[derive(Debug, Clone, PartialEq)]
struct Round {
    number: u32,
    kind: Kind,
    /// Why it failed; `None` if it passed.
    error: Option<String>,
    /// From starting QEMU until the round passed or failed.
    seconds: f64,
    /// From starting QEMU until nok-init's first line, measured outside;
    /// includes the firmware.
    host_init: Option<f64>,
    /// Seconds since the kernel started, per entry of [`STAGES`].
    stages: Vec<Option<f64>>,
}

pub fn run(options: Options) -> Result<()> {
    if !vm::kvm_available() {
        eprintln!("warning: /dev/kvm not available, using TCG emulation (slow)");
    }
    let image = rootfs::dir(Arch::X86_64).join(disk::IMAGE);
    ensure!(
        image.is_file(),
        "{} not found; build it with `cargo xtask builder run cargo xtask disk`",
        image.display()
    );
    let (code, vars_template) = ovmf::files()?;
    let work = util::target_dir().join("xtask").join("boot-loop");
    if work.exists() {
        fs::remove_dir_all(&work).with_context(|| format!("remove {}", work.display()))?;
    }
    fs::create_dir_all(&work)?;
    let e2fsck = e2fsck(&work)?;
    let ntp_port = test_ntp::start()?;
    let config = CONFIG.replace("@NTP@", &ntp_port.to_string());
    let drive = test_vm::config_drive(&work, "boot-loop", &config, None)?;
    // Each round starts from the template, unless `keep_vars` carries the
    // firmware variables over like on one real machine.
    let vars = work.join("vars.fd");
    let vars_before = work.join("vars-before.fd");
    fs::copy(&vars_template, &vars)?;
    let overlay = test_vm::disk_image(&work, &image, DiskImage::First)?;

    let total = options.count + options.grown_rounds;
    let mut rounds = Vec::new();
    let mut uuid = None;
    for number in 1..=total {
        let kind = match number {
            1 => Kind::First,
            n if n == options.count + 1 => {
                test_vm::disk_image(&work, &image, DiskImage::Grown)?;
                Kind::Grown
            }
            _ => Kind::Again,
        };
        if !options.keep_vars {
            fs::copy(&vars_template, &vars)?;
        }
        // The variables this round starts with, kept if it fails.
        fs::copy(&vars, &vars_before)?;
        let machine = Machine {
            code: &code,
            vars: &vars,
            disk: &overlay,
            drive: &drive,
        };
        let round = boot(&machine, &work, number, kind, options.timeout)?;
        println!("{}", round_line(&round));
        if round.error.is_some() {
            fs::rename(
                &vars_before,
                work.join(format!("vars-{number:03}-before.fd")),
            )?;
            fs::copy(&vars, work.join(format!("vars-{number:03}-after.fd")))?;
        }
        if number == 1 && round.error.is_none() {
            uuid = Some(state_uuid(&work, &overlay)?);
        }
        rounds.push(round);
        // Kept up to date in case the job is stopped halfway.
        fs::write(work.join("boot-loop.csv"), csv(&rounds))?;
    }

    let state = check_state(&work, &overlay, &e2fsck, uuid);
    let report = summary(&rounds, &state, !options.keep_vars);
    fs::write(work.join("boot-loop.md"), &report)?;
    println!("{report}");
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)?;
        std::io::Write::write_all(&mut file, report.as_bytes())?;
    }
    let failed = rounds.iter().filter(|r| r.error.is_some()).count();
    state?;
    if failed > 0 {
        bail!("{failed} of {total} rounds failed; see {}", work.display());
    }
    Ok(())
}

/// The machine all rounds run on.
struct Machine<'a> {
    code: &'a Path,
    vars: &'a Path,
    disk: &'a Path,
    drive: &'a Path,
}

fn boot(
    machine: &Machine<'_>,
    work: &Path,
    number: u32,
    kind: Kind,
    timeout: Duration,
) -> Result<Round> {
    let log = work.join(format!("console-{number:03}.log"));
    let mut cmd = vm::direct_boot_command(&DirectBoot {
        arch: Arch::X86_64,
        kernel: None,
        firmware: Some(vm::Firmware {
            code: machine.code,
            vars: machine.vars,
        }),
        initrd: None,
        disk: Some(machine.disk),
        config_drive: Some(machine.drive),
        append: "",
        memory_mb: 512,
        serial_log: Some(log.clone()),
        forward: None,
        // Only the round that grows the disk reboots by itself.
        ipv4_only: false,
        reboot: kind == Kind::Grown,
    });
    // QMP answers go to a file, read when a round times out.
    let qmp = work.join(format!("qmp-{number:03}.log"));
    cmd.args(["-qmp", "stdio"])
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&qmp)?);
    let limit = match kind {
        Kind::Grown => timeout * 2,
        _ => timeout,
    };
    let start = Instant::now();
    let mut child = cmd.spawn().context("failed to start QEMU")?;
    // QMP takes commands only after this. If QEMU already ended, the loop
    // below reports it.
    if let Some(stdin) = &mut child.stdin {
        let _ = stdin.write_all(b"{\"execute\":\"qmp_capabilities\"}\n");
    }
    let mut host_init = None;
    let error = loop {
        let console = test_vm::read_lossy(&log);
        if host_init.is_none() && console.contains(START[0]) {
            host_init = Some(start.elapsed().as_secs_f64());
        }
        if let Some(problem) = judge(kind, &console) {
            match problem {
                Judgement::Failed(e) => break Some(e),
                Judgement::Waiting(message) => {
                    if child.try_wait()?.is_some() {
                        break Some(format!("QEMU ended before {message:?}"));
                    }
                    if start.elapsed() > limit {
                        break Some(format!("no {message:?} in {} s", limit.as_secs()));
                    }
                }
            }
        } else {
            break None;
        }
        std::thread::sleep(POLL);
    };
    let seconds = start.elapsed().as_secs_f64();
    if error.is_none() {
        // The power cut comes at a different moment each round.
        std::thread::sleep(cut_delay(number));
    } else if child.try_wait()?.is_none() {
        // A hanging VM: what QEMU says about it, before it is killed.
        let screen = work.join(format!("screen-{number:03}.ppm"));
        if let Some(stdin) = &mut child.stdin {
            let _ = stdin.write_all(diagnostics(&screen).as_bytes());
        }
        wait_for_answers(&qmp, DIAGNOSTICS + 1);
    }
    let _ = child.kill();
    let _ = child.wait();

    let console = test_vm::read_lossy(&log);
    // Lines written during the pause count too.
    let error = error.or_else(|| match judge(kind, &console) {
        Some(Judgement::Failed(e)) => Some(e),
        _ => None,
    });
    if error.is_none() {
        let _ = fs::remove_file(&qmp);
        if number != 1 {
            // Only round 1 and failed rounds are kept.
            let _ = fs::remove_file(&log);
        }
    }
    Ok(Round {
        number,
        kind,
        error,
        seconds,
        host_init,
        stages: STAGES.iter().map(|s| stage_time(&console, s)).collect(),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Judgement {
    Failed(String),
    /// This message is not there yet.
    Waiting(&'static str),
}

/// `None` once the round has passed.
fn judge(kind: Kind, console: &str) -> Option<Judgement> {
    let mut never = test_vm::FORBIDDEN.iter().chain(NEVER);
    if let Some(text) = never.find(|t| console.contains(**t)) {
        return Some(Judgement::Failed(format!("console contains {text:?}")));
    }
    if kind != Kind::First && console.contains("formatting") {
        return Some(Judgement::Failed("STATE was formatted again".into()));
    }
    test_vm::missing_of(&kind.expected(), console).map(Judgement::Waiting)
}

/// Commands in [`diagnostics`].
const DIAGNOSTICS: usize = 4;
/// Longest wait for their answers.
const DIAGNOSTICS_WAIT: Duration = Duration::from_secs(5);

/// QMP commands for a VM that hangs: whether it runs, where the CPUs are,
/// what the firmware shows on the screen and the boot order it was given.
fn diagnostics(screen: &Path) -> String {
    let screen = screen.display().to_string().replace(['\\', '"'], "");
    format!(
        "{{\"execute\":\"query-status\"}}\n\
         {{\"execute\":\"human-monitor-command\",\"arguments\":{{\"command-line\":\"info registers -a\"}}}}\n\
         {{\"execute\":\"screendump\",\"arguments\":{{\"filename\":\"{screen}\"}}}}\n\
         {{\"execute\":\"query-block\"}}\n"
    )
}

/// Waits until the QMP log holds `count` answers, or for a few seconds.
fn wait_for_answers(qmp: &Path, count: usize) {
    let start = Instant::now();
    while start.elapsed() < DIAGNOSTICS_WAIT {
        let log = test_vm::read_lossy(qmp);
        if answers(&log) >= count {
            return;
        }
        std::thread::sleep(POLL);
    }
}

/// Answers and errors in a QMP log; events do not count.
fn answers(log: &str) -> usize {
    log.lines()
        .filter(|l| l.starts_with("{\"return\"") || l.starts_with("{\"error\""))
        .count()
}

fn cut_delay(number: u32) -> Duration {
    Duration::from_millis(u64::from(number) * 389 % MAX_CUT_DELAY_MS)
}

/// Seconds of the last `boot stage <name> at <seconds> s` line.
fn stage_time(console: &str, name: &str) -> Option<f64> {
    let prefix = format!("boot stage {name} at ");
    console.lines().rev().find_map(|line| {
        let rest = &line[line.find(&prefix)? + prefix.len()..];
        rest.split_whitespace().next()?.parse().ok()
    })
}

fn round_line(round: &Round) -> String {
    match &round.error {
        None => format!(
            "PASS round {} ({}): {:.1}s",
            round.number,
            round.kind.name(),
            round.seconds
        ),
        Some(e) => format!(
            "FAIL round {} ({}): {e} ({:.1}s)",
            round.number,
            round.kind.name(),
            round.seconds
        ),
    }
}

/// e2fsck of the build, for the check at the end.
fn e2fsck(work: &Path) -> Result<PathBuf> {
    let (_, data) = e2fsprogs::programs("x86_64")?
        .into_iter()
        .find(|(name, _)| *name == "e2fsck")
        .context("e2fsck not built")?;
    let path = work.join("e2fsck");
    fs::write(&path, data)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(path)
}

/// Copies the STATE partition out of the overlay; returns its path.
fn copy_state(work: &Path, overlay: &Path) -> Result<PathBuf> {
    let raw = work.join("disk.raw");
    let _ = fs::remove_file(&raw);
    let mut convert = Command::new("qemu-img");
    convert
        .args(["convert", "-q", "-O", "raw"])
        .arg(overlay)
        .arg(&raw);
    util::run(convert)?;
    let state = work.join("state.ext4");
    let result = extract_state(&raw, &state);
    let _ = fs::remove_file(&raw);
    result?;
    Ok(state)
}

fn extract_state(raw: &Path, out: &Path) -> Result<()> {
    const SECTOR: u64 = 512;
    let disk = fs::File::open(raw)?;
    let sectors = disk.metadata()?.len() / SECTOR;
    let read = |lba: u64, len: usize| {
        let mut buf = vec![0; len];
        disk.read_exact_at(&mut buf, lba * SECTOR).ok()?;
        Some(buf)
    };
    let table = gpt::read_table(read, SECTOR, sectors).map_err(|e| anyhow::anyhow!("{e}"))?;
    let entry = table
        .entries
        .iter()
        .find(|e| e.is_state())
        .context("no STATE partition in the table")?;
    let start = entry.first_lba * SECTOR;
    let len = entry.sectors() * SECTOR;
    let file = fs::File::create(out)?;
    file.set_len(len)?;
    let mut buf = vec![0; 1 << 20];
    let mut done = 0;
    while done < len {
        let n = buf.len().min(usize::try_from(len - done)?);
        let chunk = &mut buf[..n];
        disk.read_exact_at(chunk, start + done)?;
        // Leaves the copy sparse.
        if chunk.iter().any(|&b| b != 0) {
            file.write_all_at(chunk, done)?;
        }
        done += n as u64;
    }
    Ok(())
}

/// Volume name and UUID of an ext4 superblock.
fn superblock(fs_image: &Path) -> Result<(String, [u8; 16])> {
    let mut sb = [0; 1024];
    fs::File::open(fs_image)?.read_exact_at(&mut sb, 1024)?;
    ensure!(sb[0x38..0x3a] == [0x53, 0xef], "no ext4 filesystem");
    let mut uuid = [0; 16];
    uuid.copy_from_slice(&sb[0x68..0x78]);
    let name = &sb[0x78..0x88];
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    Ok((String::from_utf8_lossy(&name[..end]).into_owned(), uuid))
}

fn state_uuid(work: &Path, overlay: &Path) -> Result<[u8; 16]> {
    let state = copy_state(work, overlay)?;
    let (_, uuid) = superblock(&state)?;
    let _ = fs::remove_file(&state);
    Ok(uuid)
}

/// What the check at the end found.
type StateCheck = Result<String>;

fn check_state(work: &Path, overlay: &Path, e2fsck: &Path, first: Option<[u8; 16]>) -> StateCheck {
    let state = copy_state(work, overlay)?;
    let (name, uuid) = superblock(&state)?;
    ensure!(
        name == "nok-state",
        "the STATE filesystem is named {name:?}"
    );
    let first = first.context("round 1 failed, so there is no UUID to compare")?;
    ensure!(
        uuid == first,
        "the STATE filesystem was made again: UUID {} instead of {}",
        hex(&uuid),
        hex(&first)
    );
    // The last round ended with a power cut, so the journal of the copy is
    // replayed first, as the next mount would. Nothing else is repaired.
    let replay = e2fsck_run(e2fsck, &["-E", "journal_only", "-y"], &state)?;
    ensure!(
        replay.0 <= 1,
        "replaying the journal failed (exit code {}):\n{}",
        replay.0,
        replay.1
    );
    let check = e2fsck_run(e2fsck, &["-fn"], &state)?;
    ensure!(
        check.0 == 0,
        "e2fsck -fn found problems (exit code {}):\n{}",
        check.0,
        check.1
    );
    Ok(format!(
        "STATE kept UUID {} since round 1; after replaying the journal, \
         `e2fsck -fn` found no problems",
        hex(&uuid)
    ))
}

/// Exit code and output.
fn e2fsck_run(e2fsck: &Path, args: &[&str], fs_image: &Path) -> Result<(i32, String)> {
    let output = Command::new(e2fsck)
        .args(args)
        .arg(fs_image)
        .output()
        .context("run e2fsck")?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((output.status.code().unwrap_or(-1), text))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Nearest-rank percentile of sorted values.
fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (p / 100.0 * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.clamp(1, sorted.len()) - 1).copied()
}

fn seconds(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| format!("{v:.3}"))
}

fn csv(rounds: &[Round]) -> String {
    let mut out = format!(
        "round,kind,result,seconds,host_init,{},error\n",
        STAGES.join(",")
    );
    for r in rounds {
        let stages: Vec<String> = r.stages.iter().map(|s| seconds(*s)).collect();
        let error = r.error.as_deref().unwrap_or("").replace(['"', '\n'], " ");
        let _ = writeln!(
            out,
            "{},{},{},{:.3},{},{},\"{error}\"",
            r.number,
            r.kind.name(),
            if r.error.is_none() { "pass" } else { "fail" },
            r.seconds,
            seconds(r.host_init),
            stages.join(",")
        );
    }
    out
}

/// Markdown: the result, then the times. Statistics leave out round 1 (the
/// first boot formats STATE) and the rounds after the disk grew.
fn summary(rounds: &[Round], state: &StateCheck, fresh_vars: bool) -> String {
    let failed: Vec<&Round> = rounds.iter().filter(|r| r.error.is_some()).collect();
    let mut out = String::from("## Boot loop (WBS 1.13)\n\n");
    let _ = writeln!(
        out,
        "- Rounds: {}, passed: {}, failed: {}",
        rounds.len(),
        rounds.len() - failed.len(),
        failed.len()
    );
    let _ = writeln!(
        out,
        "- Each round ends with a power cut (QEMU killed) up to {} s after the last check",
        MAX_CUT_DELAY_MS / 1000
    );
    let _ = writeln!(
        out,
        "- Firmware variables: {}",
        if fresh_vars {
            "new for every round"
        } else {
            "kept from round to round (--keep-vars)"
        }
    );
    match state {
        Ok(text) => {
            let _ = writeln!(out, "- {text}");
        }
        Err(e) => {
            let _ = writeln!(out, "- STATE check FAILED: {e:#}");
        }
    }
    for r in &failed {
        let _ = writeln!(out, "- {}", round_line(r));
    }

    let steady: Vec<&Round> = rounds
        .iter()
        .filter(|r| r.error.is_none() && r.kind == Kind::Again)
        .collect();
    let first = rounds.first();
    out.push_str(
        "\nSeconds since the kernel started (host: since QEMU started). \
         Round 1 apart; p50 to max over the other passed rounds before the disk grew.\n\n",
    );
    out.push_str("| stage | round 1 | n | p50 | p95 | p99 | max |\n");
    out.push_str("|---|---|---|---|---|---|---|\n");
    let mut row = |name: &str, value: &dyn Fn(&Round) -> Option<f64>| {
        let mut values: Vec<f64> = steady.iter().filter_map(|r| value(r)).collect();
        values.sort_by(f64::total_cmp);
        let _ = writeln!(
            out,
            "| {name} | {} | {} | {} | {} | {} | {} |",
            seconds(first.and_then(value)),
            values.len(),
            seconds(percentile(&values, 50.0)),
            seconds(percentile(&values, 95.0)),
            seconds(percentile(&values, 99.0)),
            seconds(values.last().copied()),
        );
    };
    row("host: nok-init", &|r| r.host_init);
    for (i, name) in STAGES.iter().enumerate() {
        row(name, &|r| r.stages.get(i).copied().flatten());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONSOLE: &str = "\
[    1.9] nok-init: version 0.0.0, started as pid 1
[    1.9] nok-init: root is erofs (ro)
nok-state: STATE partition /dev/vda6 (64 MiB)
nok-state: checked /dev/vda6
nok-state: /dev/vda6 mounted on /var
[    2.1] nok-init: /var is on the STATE partition
INFO nokd: nokd started version=\"0.0.0\"
INFO nokd::boot: boot stage init.start at 1.931 s, recorded by nok-init
INFO nokd::boot: boot stage state.done at 2.105 s (disk), recorded by nok-init
INFO nokd::boot: boot stage network.up at 4.877 s (eth0 10.0.2.15/24)
INFO nokd::boot: boot stage time.sync at 5.682 s
";

    #[test]
    fn a_full_boot_passes() {
        assert_eq!(judge(Kind::Again, CONSOLE), None);
    }

    #[test]
    fn a_boot_waits_for_the_last_stage() {
        let early = CONSOLE.replace("time.sync", "x");
        assert_eq!(
            judge(Kind::Again, &early),
            Some(Judgement::Waiting("boot stage time.sync at"))
        );
    }

    #[test]
    fn formatting_again_and_memory_fail() {
        let formatted = CONSOLE.replace("checked", "formatting");
        assert!(matches!(
            judge(Kind::Again, &formatted),
            Some(Judgement::Failed(_))
        ));
        let memory = format!("{CONSOLE}/var is in memory: no STATE partition\n");
        assert!(matches!(
            judge(Kind::Again, &memory),
            Some(Judgement::Failed(_))
        ));
        let panic = format!("{CONSOLE}Kernel panic - not syncing\n");
        assert!(matches!(
            judge(Kind::Again, &panic),
            Some(Judgement::Failed(_))
        ));
    }

    #[test]
    fn the_first_round_must_format() {
        assert!(matches!(
            judge(Kind::First, CONSOLE),
            Some(Judgement::Waiting("formatting /dev/"))
        ));
    }

    #[test]
    fn stage_times_come_from_the_last_line() {
        assert_eq!(stage_time(CONSOLE, "network.up"), Some(4.877));
        assert_eq!(stage_time(CONSOLE, "init.start"), Some(1.931));
        assert_eq!(stage_time(CONSOLE, "api.open"), None);
        let twice = format!("{CONSOLE}boot stage time.sync at 9.000 s\n");
        assert_eq!(stage_time(&twice, "time.sync"), Some(9.0));
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&values, 50.0), Some(50.0));
        assert_eq!(percentile(&values, 95.0), Some(95.0));
        assert_eq!(percentile(&values, 99.0), Some(99.0));
        assert_eq!(percentile(&[3.0], 99.0), Some(3.0));
        assert_eq!(percentile(&[1.0, 2.0], 50.0), Some(1.0));
        assert_eq!(percentile(&[], 50.0), None);
    }

    #[test]
    fn diagnostics_are_one_qmp_command_per_line() {
        let text = diagnostics(Path::new("/w/screen-064.ppm"));
        assert_eq!(text.lines().count(), DIAGNOSTICS);
        assert!(text.contains("\"query-status\""));
        assert!(text.contains("\"command-line\":\"info registers -a\""));
        assert!(text.contains("\"filename\":\"/w/screen-064.ppm\""));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn only_answers_are_counted() {
        let log = "{\"QMP\": {\"version\": {}}}\n\
                   {\"return\": {}}\n\
                   {\"timestamp\": {}, \"event\": \"RESET\"}\n\
                   {\"return\": {\"status\": \"running\", \"running\": true}}\n\
                   {\"error\": {\"class\": \"GenericError\"}}\n";
        assert_eq!(answers(log), 3);
    }

    #[test]
    fn the_power_cut_moves_within_the_limit() {
        let delays: Vec<_> = (1..=100).map(cut_delay).collect();
        assert!(
            delays
                .iter()
                .all(|d| *d < Duration::from_millis(MAX_CUT_DELAY_MS))
        );
        let distinct: std::collections::BTreeSet<_> = delays.iter().collect();
        assert!(distinct.len() > 50);
    }

    fn round(number: u32, kind: Kind, init: f64, error: Option<&str>) -> Round {
        Round {
            number,
            kind,
            error: error.map(str::to_owned),
            seconds: 9.0,
            host_init: Some(init + 1.0),
            stages: vec![Some(init), None, None, None, None, None, Some(init + 4.0)],
        }
    }

    #[test]
    fn reports_list_every_round_and_leave_round_1_out_of_the_statistics() {
        let rounds = vec![
            round(1, Kind::First, 9.0, None),
            round(2, Kind::Again, 2.0, None),
            round(3, Kind::Again, 4.0, Some("no \"x\" in 60 s")),
            round(4, Kind::Grown, 8.0, None),
        ];
        let csv = csv(&rounds);
        assert!(csv.starts_with("round,kind,result,seconds,host_init,init.start,"));
        assert!(csv.contains("\n2,again,pass,9.000,3.000,2.000,-,"));
        assert!(
            csv.contains("\n3,again,fail,9.000,5.000,4.000,-,-,-,-,-,8.000,\"no  x  in 60 s\"\n")
        );
        let report = summary(&rounds, &Ok("STATE fine".into()), false);
        assert!(report.contains("- Firmware variables: kept from round to round"));
        let fresh = summary(&rounds, &Ok("STATE fine".into()), true);
        assert!(fresh.contains("- Firmware variables: new for every round"));
        assert!(report.contains("- Rounds: 4, passed: 3, failed: 1\n"));
        assert!(report.contains("- FAIL round 3 (again): no \"x\" in 60 s (9.0s)\n"));
        assert!(report.contains("| init.start | 9.000 | 1 | 2.000 | 2.000 | 2.000 | 2.000 |\n"));
        assert!(report.contains("| host: nok-init | 10.000 | 1 | 3.000 |"));
        let failed = summary(&rounds, &Err(anyhow::anyhow!("e2fsck")), false);
        assert!(failed.contains("- STATE check FAILED: e2fsck\n"));
    }

    #[test]
    fn superblocks_give_name_and_uuid() {
        let dir = std::env::temp_dir().join(format!("boot-loop-sb-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fs");
        let mut data = vec![0u8; 4096];
        data[1024 + 0x38] = 0x53;
        data[1024 + 0x39] = 0xef;
        data[1024 + 0x68..1024 + 0x78].copy_from_slice(&[7; 16]);
        data[1024 + 0x78..1024 + 0x81].copy_from_slice(b"nok-state");
        fs::write(&path, &data).unwrap();
        assert_eq!(
            superblock(&path).unwrap(),
            ("nok-state".to_owned(), [7; 16])
        );
        data[1024 + 0x38] = 0;
        fs::write(&path, &data).unwrap();
        assert!(superblock(&path).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_state_partition_is_copied_out_of_a_disk() {
        let dir = std::env::temp_dir().join(format!("boot-loop-gpt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("disk.raw");
        let (start, len) = test_vm::new_state_disk(&raw).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&raw)
            .unwrap()
            .write_all_at(b"state data", start)
            .unwrap();
        let out = dir.join("state");
        extract_state(&raw, &out).unwrap();
        let copied = fs::read(&out).unwrap();
        assert_eq!(copied.len() as u64, len);
        assert_eq!(&copied[..10], b"state data");
        fs::remove_dir_all(&dir).unwrap();
    }
}
