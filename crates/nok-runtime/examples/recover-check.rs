//! VM test of supervision across a nokd restart: the `recover` boot of
//! `cargo xtask test vm` (WBS 2.11). Never part of a disk image.
//!
//! nok-init runs it in place of nokd. The first run makes containers with
//! state files, as nokd would, and kills itself:
//!
//! - `alive` runs on for a while, its output pipe kept in the vault
//! - `ends` ends at once, while no nokd runs: nok-init keeps its exit code
//! - `waiting` is created and never started
//! - `stray` is made by a runtime without state files, like a container whose
//!   nokd died before writing its state
//!
//! nok-init starts it again; the second run becomes the real nokd, which must
//! find them again (`supervision:` and `container <id>:` lines), and log
//! `alive`'s exit code once it ends.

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
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    use nok_runtime::config::{
        Config, Linux, Mount, Namespace, NamespaceType, OCI_VERSION, Process, Root, User,
    };
    use nok_runtime::state::{self, Store};
    use nok_runtime::vault::VaultClient;
    use nok_runtime::{CGROUP_ROOT, Helper, Runtime, STATE_DIR, Stdio};
    use rustix::process::Signal;

    const WORK: &str = "/run/recover-check";
    /// Written before the first run kills itself.
    const PHASE: &str = "/run/recover-check/phase";
    const ROOTFS: &str = "/run/recover-check/rootfs";
    /// How long `alive` runs: past the restart and the recovery.
    const ALIVE_SECONDS: &str = "8";

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("runtime-init") => std::process::exit(nok_runtime::helper_main(&args[2..])),
            Some("payload") => std::process::exit(payload(&args[2..])),
            _ => {}
        }
        if Path::new(PHASE).exists() {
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

        let (read, write) = pipe()?;
        let stdio = Stdio {
            stdin: None,
            stdout: Some(write),
            stderr: None,
        };
        let mut alive = runtime
            .create(
                "alive",
                &config("alive", &["run", ALIVE_SECONDS, "9"]),
                stdio,
            )
            .map_err(|e| format!("create alive: {e}"))?;
        runtime
            .keep(&mut alive, "stdout", read.as_fd())
            .map_err(|e| format!("keep: {e}"))?;
        runtime
            .start(&mut alive)
            .map_err(|e| format!("start alive: {e}"))?;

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

    /// In a container: prints that it started, sleeps `seconds` and exits
    /// with `code`.
    fn payload(args: &[String]) -> i32 {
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

    fn pipe() -> Result<(OwnedFd, OwnedFd), String> {
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(|e| e.to_string())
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
                .map(|typ| Namespace { typ })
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
