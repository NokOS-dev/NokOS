//! VM test of supervision across a nokd restart: the `recover` boot of
//! `cargo xtask test vm` (WBS 2.11). Never part of a disk image.
//!
//! nok-init runs it in place of nokd. The first run makes containers with
//! state files, as nokd would, and kills itself:
//!
//! - `alive` writes numbered lines for a while; its output pipes are kept in
//!   the vault and copied into its log (WBS 2.12), and it goes on writing
//!   while no nokd runs
//! - `ends` ends at once, while no nokd runs: nok-init keeps its exit code
//! - `waiting` is created and never started
//! - `stray` is made by a runtime without state files, like a container whose
//!   nokd died before writing its state
//!
//! nok-init starts it again; the second run becomes the real nokd, which must
//! find them again (`supervision:` and `container <id>:` lines), go on
//! copying `alive`'s output into the same log, and log `alive`'s exit code
//! once it ends. Before it becomes nokd, the second run starts `log-check`,
//! which waits for `alive`'s last line and checks that the log misses none.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("recover-check runs only on Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    use std::time::Instant;

    use nok_runtime::config::{
        Config, Linux, Mount, Namespace, NamespaceType, OCI_VERSION, Process, Root, User,
    };
    use nok_runtime::log::{self, LogFile, Rotation, Stream};
    use nok_runtime::state::{self, Store};
    use nok_runtime::vault::VaultClient;
    use nok_runtime::{CGROUP_ROOT, Helper, Runtime, STATE_DIR, Stdio};
    use rustix::process::Signal;

    const WORK: &str = "/run/recover-check";
    /// Written before the first run kills itself.
    const PHASE: &str = "/run/recover-check/phase";
    const ROOTFS: &str = "/run/recover-check/rootfs";
    /// `alive` writes this many numbered lines to its standard output, and
    /// one in every [`ERR_EVERY`] to its standard error as well...
    const LINES: u32 = 60_000;
    const ERR_EVERY: u32 = 1_000;
    /// ... over this many seconds: past the restart and the recovery.
    const LINE_SECONDS: u64 = 6;
    /// Then it prints [`LAST`], waits this long and exits with code 9.
    const LINGER_SECONDS: u64 = 2;
    const LAST: &str = "done";
    /// How long `log-check` waits for [`LAST`] in the log.
    const LOG_WAIT: Duration = Duration::from_secs(30);

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("runtime-init") => std::process::exit(nok_runtime::helper_main(&args[2..])),
            Some("payload") => std::process::exit(payload(&args[2..])),
            Some("log-check") => std::process::exit(log_check()),
            _ => {}
        }
        if Path::new(PHASE).exists() {
            // It reads the log on its own; this process becomes nokd.
            let me = std::env::current_exe().map_err(|e| e.to_string());
            if let Err(e) = me.and_then(|me| {
                Command::new(me)
                    .arg("log-check")
                    .spawn()
                    .map_err(|e| e.to_string())
            }) {
                fail(&format!("cannot start log-check: {e}"));
            }
            // The second run: the real nokd, with the vault socket nok-init
            // gave this process. No certificates: the API stays closed.
            let error = Command::new("/usr/bin/nokd-real")
                .args(["--cert", "/nonexistent"])
                .exec();
            fail(&format!("cannot run nokd: {error}"));
        }
        if let Err(why) = first_run() {
            fail(&why);
        }
        println!("recover-check: before kill ok");
        let _ = std::io::stdout().flush();
        let _ = rustix::process::kill_process(rustix::process::getpid(), Signal::KILL);
        fail("still alive after SIGKILL");
    }

    /// Prints the failure and stays up like nokd, so nok-init does not
    /// restart it.
    fn fail(why: &str) -> ! {
        println!("recover-check: FAILED {why}");
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    fn first_run() -> Result<(), String> {
        // First: taking it marks it close-on-exec, so no container gets it.
        let vault = match VaultClient::from_env() {
            Ok(Some(vault)) => vault,
            other => return Err(format!("no vault socket: {other:?}")),
        };
        rustix::process::set_child_subreaper(Some(rustix::process::getpid()))
            .map_err(|e| format!("subreaper: {e}"))?;
        prepare()?;
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let helper = Helper {
            program: me,
            args: vec!["runtime-init".to_owned()],
        };
        let bare = Runtime::new(STATE_DIR, CGROUP_ROOT, helper);
        let runtime = bare
            .clone()
            .with_store(Store::new(state::DIR))
            .with_vault(vault);

        // As nokd does: pipes kept in the vault, copied by a thread that
        // dies with this process in the middle of the output.
        let (stdio, pipes) = log::pipes().map_err(|e| format!("pipes: {e}"))?;
        let mut alive = runtime
            .create("alive", &config("alive", &["count", "9"]), stdio)
            .map_err(|e| format!("create alive: {e}"))?;
        let path = log::debug_log_path("alive");
        let output = runtime
            .log_to(&mut alive, pipes, &path)
            .map_err(|e| format!("log_to: {e}"))?;
        let mut file =
            LogFile::open(&path, Rotation::default()).map_err(|e| format!("open log: {e}"))?;
        std::thread::spawn(move || output.copy(&mut file, |_| {}));
        runtime
            .start(&mut alive)
            .map_err(|e| format!("start alive: {e}"))?;
        // Killed while it writes.
        std::thread::sleep(Duration::from_millis(500));

        let mut ends = runtime
            .create(
                "ends",
                &config("ends", &["run", "0", "7"]),
                Stdio::default(),
            )
            .map_err(|e| format!("create ends: {e}"))?;
        runtime
            .start(&mut ends)
            .map_err(|e| format!("start ends: {e}"))?;

        runtime
            .create(
                "waiting",
                &config("waiting", &["run", "0", "0"]),
                Stdio::default(),
            )
            .map_err(|e| format!("create waiting: {e}"))?;
        bare.create(
            "stray",
            &config("stray", &["run", "0", "0"]),
            Stdio::default(),
        )
        .map_err(|e| format!("create stray: {e}"))?;

        for id in ["alive", "ends", "waiting"] {
            let path = Path::new(state::DIR).join(format!("{id}.json"));
            if !path.exists() {
                return Err(format!("no state file {}", path.display()));
            }
        }
        if Path::new(state::DIR).join("stray.json").exists() {
            return Err("stray has a state file".to_owned());
        }
        fs::write(PHASE, "killed").map_err(|e| e.to_string())
    }

    /// In a container. `run <seconds> <code>`: prints that it started,
    /// sleeps and exits with `code`. `count <code>`: writes [`LINES`]
    /// numbered lines, [`LAST`], lingers and exits with `code`.
    fn payload(args: &[String]) -> i32 {
        if let [mode, code] = args
            && mode == "count"
        {
            return code.parse().map_or(2, count);
        }
        let [mode, seconds, code] = args else {
            return 2;
        };
        let (Ok(seconds), Ok(code)) = (seconds.parse::<u64>(), code.parse::<i32>()) else {
            return 2;
        };
        if mode != "run" {
            return 2;
        }
        println!("started");
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_secs(seconds));
        code
    }

    /// Writes `line <n>` for n in 1..=[`LINES`] in batches over
    /// [`LINE_SECONDS`], and `err <n>` to standard error for every
    /// [`ERR_EVERY`]th.
    fn count(code: i32) -> i32 {
        const BATCH: u32 = 100;
        let pause = Duration::from_secs(LINE_SECONDS) / (LINES / BATCH);
        let mut out = std::io::stdout().lock();
        let mut err = std::io::stderr().lock();
        let mut batch = String::new();
        for n in 1..=LINES {
            batch.push_str(&format!("line {n:06}\n"));
            if n % ERR_EVERY == 0 && writeln!(err, "err {n:06}").is_err() {
                return 3;
            }
            if n % BATCH == 0 {
                if out.write_all(batch.as_bytes()).is_err() || out.flush().is_err() {
                    return 3;
                }
                batch.clear();
                std::thread::sleep(pause);
            }
        }
        if writeln!(out, "{LAST}").is_err() || out.flush().is_err() {
            return 3;
        }
        std::thread::sleep(Duration::from_secs(LINGER_SECONDS));
        code
    }

    /// Waits for `alive`'s last line in its log, then checks that every
    /// numbered line is there in order. Lines may come twice, where nokd
    /// was killed (`nok_runtime::log` copies at least once), never not at
    /// all. Prints the result; 0 when it passed.
    fn log_check() -> i32 {
        let path = log::debug_log_path("alive");
        let deadline = Instant::now() + LOG_WAIT;
        let lines = loop {
            let lines = log::tail(&path, None).unwrap_or_default();
            let done = lines
                .iter()
                .any(|l| l.stream == Stream::Stdout && l.content == LAST.as_bytes());
            if done {
                break lines;
            }
            if Instant::now() >= deadline {
                println!("recover-check: FAILED no {LAST:?} in {}", path.display());
                return 1;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let mut want = [1, ERR_EVERY];
        let mut twice = 0;
        for line in &lines {
            let text = String::from_utf8_lossy(&line.content);
            let (prefix, slot, step) = match line.stream {
                Stream::Stdout => ("line ", 0, 1),
                Stream::Stderr => ("err ", 1, ERR_EVERY),
            };
            let Some(n) = text
                .strip_prefix(prefix)
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if n == want[slot] {
                want[slot] += step;
            } else if n < want[slot] {
                twice += 1;
            } else {
                println!(
                    "recover-check: FAILED {} line {} missing, next was {n}",
                    line.stream.as_str(),
                    want[slot]
                );
                return 1;
            }
        }
        if want != [LINES + 1, LINES + ERR_EVERY] {
            println!("recover-check: FAILED log ends before {want:?}");
            return 1;
        }
        println!("recover-check: log kept {LINES} lines ok ({twice} copied twice)");
        0
    }

    fn prepare() -> Result<(), String> {
        for dir in ["bin", "proc"] {
            fs::create_dir_all(Path::new(ROOTFS).join(dir)).map_err(|e| e.to_string())?;
        }
        fs::create_dir_all(WORK).map_err(|e| e.to_string())?;
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let copy = Path::new(ROOTFS).join("bin/check");
        fs::copy(&me, &copy).map_err(|e| format!("copy {}: {e}", me.display()))?;
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
    }

    fn config(id: &str, payload: &[&str]) -> Config {
        let mut args = vec!["check".to_owned(), "payload".to_owned()];
        args.extend(payload.iter().map(|s| (*s).to_owned()));
        Config {
            oci_version: OCI_VERSION.to_owned(),
            process: Process {
                args,
                env: vec!["PATH=/bin".to_owned()],
                cwd: "/".to_owned(),
                user: User {
                    uid: 0,
                    gid: 0,
                    additional_gids: Vec::new(),
                },
                capabilities: None,
                no_new_privileges: false,
                apparmor: None,
            },
            root: Root {
                path: ROOTFS.to_owned(),
                readonly: true,
            },
            hostname: Some(id.to_owned()),
            mounts: vec![Mount {
                destination: "/proc".to_owned(),
                typ: Some("proc".to_owned()),
                source: Some("proc".to_owned()),
                options: ["nosuid", "noexec", "nodev"].map(str::to_owned).to_vec(),
            }],
            linux: Linux {
                namespaces: [
                    NamespaceType::Pid,
                    NamespaceType::Network,
                    NamespaceType::Mount,
                    NamespaceType::Ipc,
                    NamespaceType::Uts,
                    NamespaceType::Cgroup,
                ]
                .into_iter()
                .map(Namespace::new)
                .collect(),
                cgroups_path: None,
                resources: None,
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
            },
        }
    }
}
