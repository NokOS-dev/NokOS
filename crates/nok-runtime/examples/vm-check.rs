//! VM test of nok-runtime: the `runtime` boot of `cargo xtask test vm`
//! (WBS 2.8). Never part of a disk image.
//!
//! nok-init runs it in place of nokd. It is its own container helper
//! (`runtime-init`) and the program inside the containers (`payload <mode>`):
//! a copy of it is the only file in the containers' root. Each check prints
//! `runtime-check: <name> ok` or `runtime-check: FAILED <name>: <why>`, then
//! `runtime-check: all passed` if none failed.
//!
//! It checks cgroup limits and statistics (WBS 2.9): an over-limit
//! container is OOM-killed, a CPU quota throttles, a pids limit stops fork.
//! And pod sandboxes (WBS 3.5): pinned namespaces, host name, sysctls, `lo`.
//! And exec into a running container, with and without a tty, and a port in
//! a sandbox's network (WBS 3.11).
//!
//! It also tests nok-init's vault (WBS 2.3): it puts a container's output pipe
//! in the vault and kills itself; nok-init starts it again, and the second run
//! gets the pipe and the container's exit code back.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("runtime-check runs only on Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(target_os = "linux")]
#[path = "vm-check/sandbox.rs"]
mod sandbox;

#[cfg(target_os = "linux")]
#[path = "vm-check/exec.rs"]
mod exec;

#[cfg(target_os = "linux")]
#[path = "vm-check/execsync_payload.rs"]
mod execsync_payload;

#[cfg(target_os = "linux")]
#[path = "vm-check/pod_init.rs"]
mod pod_init;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::io::{self, BufRead, Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::path::Path;
    use std::time::{Duration, Instant};

    use nok_common::init_proto::{self as proto, Ended, ErrorCode, ProcessId, Reply, Request};
    use nok_common::proc_stat;
    use nok_runtime::config::{
        Capabilities, Config, Cpu, DEFAULT_READONLY_PATHS, Linux, Memory, Mount, Namespace,
        NamespaceType, OCI_VERSION, Pids, Process, Resources, Root, User, masked_paths,
    };
    use nok_runtime::log::{self, LogFile, Rotation, Stream, entry, rotated};
    use nok_runtime::vault::VaultClient;
    use nok_runtime::{Container, Error, Exit, Helper, Runtime, Status, Stdio};
    use nok_runtime::{kernel, seccomp};
    use rustix::process::Signal;
    use std::os::fd::AsFd;

    /// Written before the first run kills itself: its number of failures.
    const PHASE: &str = "/run/runtime-check/phase";
    /// PID and start time of the container left behind.
    const KEPT: &str = "/run/runtime-check/kept";
    /// Vault key of that container's output pipe.
    const KEY: &[u8] = b"ctr/kept/stdout";
    const ROOTFS: &str = "/run/runtime-check/rootfs";
    /// The log of the `logs` check, in its own directory.
    const LOG: &str = "/run/runtime-check/pods/nok-debug_logs_logs/logs/0.log";
    /// What the `chatty` payload writes: numbered lines to standard output,
    /// one in every [`ERR_EVERY`] to standard error as well, then a line
    /// longer than an entry and a last line without `\n`.
    const CHATTY_LINES: u32 = 5_000;
    const ERR_EVERY: u32 = 100;
    const LONG_LINE: usize = 40_000;
    /// Small files, so that the output rotates and the oldest goes.
    const LOG_ROTATION: Rotation = Rotation::Size {
        max_size: 64 * 1024,
        max_files: 4,
    };
    const STATE: &str = "/run/nok/containers";
    const CGROUPS: &str = "/sys/fs/cgroup";
    /// Devices the kernel creates in every new network namespace.
    const TUNNEL_FALLBACKS: &[&str] = &[
        "sit0", "tunl0", "ip6tnl0", "ip6gre0", "gre0", "gretap0", "erspan0", "ip_vti0", "ip6_vti0",
    ];
    const EXPECTED: &str = "pid=1 host=inspect uid=1000 gid=1000 groups=2000 net=lo \
                            root=ro proc=ok dev=ok cwd=/home fds=0,1,2";

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("runtime-init") => std::process::exit(nok_runtime::helper_main(&args[2..])),
            Some("pod-init-fixture") => {
                if let Err(error) = super::pod_init::subprocess(&args[2..]) {
                    eprintln!("pod-init fixture: {error}");
                    std::process::exit(1);
                }
                return;
            }
            Some("payload") if args.get(2).is_some_and(|mode| mode == "execsync-reap") => {
                std::process::exit(super::execsync_payload::run(
                    args.get(3).map_or("", String::as_str),
                ));
            }
            Some("payload") => std::process::exit(payload(args.get(2).map_or("", String::as_str))),
            _ => {}
        }
        // The second run, after the first killed itself (WBS 2.3).
        if let Ok(text) = fs::read_to_string(PHASE) {
            let earlier: usize = text.trim().parse().unwrap_or(1);
            conclude(earlier + report("vault after restart", vault_after_restart()));
        }
        let mut failed = scenario();
        // Taken only now: the containers above were made while this process
        // held the socket without close-on-exec.
        let mut client = match VaultClient::from_env() {
            Ok(Some(client)) => client,
            other => conclude(failed + report("vault", Err(format!("no vault socket: {other:?}")))),
        };
        failed += report("vault misuse", vault_misuse(&mut client));
        match vault_before_kill(&runtime(), &mut client, failed) {
            // Killed itself; never here.
            Ok(()) => conclude(failed),
            Err(why) => conclude(failed + report("vault before kill", Err(why))),
        }
    }

    /// Prints the result and stays up like nokd: nok-init would restart it.
    fn conclude(failed: usize) -> ! {
        if failed == 0 {
            println!("runtime-check: all passed");
        } else {
            println!("runtime-check: FAILED {failed} checks");
        }
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    /// Prints one result; 1 if it failed.
    fn report(name: &str, result: Result<(), String>) -> usize {
        match result {
            Ok(()) => {
                println!("runtime-check: {name} ok");
                0
            }
            Err(why) => {
                println!("runtime-check: FAILED {name}: {why}");
                1
            }
        }
    }

    fn runtime() -> Runtime {
        Runtime::new(
            STATE,
            CGROUPS,
            Helper {
                program: std::env::current_exe()
                    .unwrap_or_else(|_| "/usr/bin/runtime-check".into()),
                args: vec!["runtime-init".to_owned()],
            },
        )
    }

    fn scenario() -> usize {
        if let Err(e) = prepare() {
            return report("prepare", Err(e));
        }
        let runtime = runtime();
        report("kernel features", kernel_features())
            + report("inspect", inspect(&runtime))
            + report("exit code", exit_code(&runtime))
            + report("stdin", stdin(&runtime))
            + report("stop", stop(&runtime))
            + report("kill before start", kill_before_start(&runtime))
            + report("setup error", setup_error(&runtime))
            + report("exists", exists(&runtime))
            + report("cgroup limits", cgroup_limits(&runtime))
            + report("oom kill", oom_kill(&runtime))
            + report("cpu quota", cpu_quota(&runtime))
            + report("pids limit", pids_limit(&runtime))
            + report("security root", security(&runtime, 0))
            + report("security user", security(&runtime, 1000))
            + report("logs", logs(&runtime))
            + report("sandbox", super::sandbox::own_namespaces(helper()))
            + report(
                "sandbox host and failure",
                super::sandbox::host_and_failure(helper()),
            )
            + report("sandbox join", sandbox_join(&runtime))
            + report("exec", super::exec::exec(&runtime))
            + report("sandbox connect", super::exec::connect())
            + report(
                "pod-init",
                super::pod_init::run().map_err(|e| e.to_string()),
            )
    }

    /// A container joins a sandbox's network, IPC and UTS namespaces by path
    /// (WBS 3.8): it sees the sandbox's host name and pinned namespaces.
    fn sandbox_join(runtime: &Runtime) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;

        use nok_runtime::Sandboxes;
        use nok_runtime::sandbox::{NsKind, SandboxSpec};

        let sandboxes = Sandboxes::new("/run/runtime-check/join", helper());
        sandboxes.prepare().map_err(|e| format!("prepare: {e}"))?;
        let spec = SandboxSpec {
            network: true,
            ipc: true,
            uts: true,
            hostname: Some("joined".to_owned()),
            ..SandboxSpec::default()
        };
        sandboxes
            .create("pod", &spec)
            .map_err(|e| format!("create sandbox: {e}"))?;
        let checked = (|| {
            let mut config = config("joined", "namespaces");
            config.hostname = None;
            config.linux.namespaces.retain(|ns| {
                !matches!(
                    ns.typ,
                    NamespaceType::Network | NamespaceType::Ipc | NamespaceType::Uts
                )
            });
            let mut expected = "host=joined".to_owned();
            for (kind, typ) in [
                (NsKind::Net, NamespaceType::Network),
                (NsKind::Ipc, NamespaceType::Ipc),
                (NsKind::Uts, NamespaceType::Uts),
            ] {
                let path = sandboxes.ns_path("pod", kind);
                let inode = fs::metadata(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))?
                    .ino();
                expected.push_str(&format!(" {}={inode}", kind.name()));
                config
                    .linux
                    .namespaces
                    .push(Namespace::join(typ, path.to_string_lossy()));
            }
            let (exit, out) = run_with(runtime, "joined", &config, None)?;
            if exit != Exit::Code(0) || out.trim() != expected {
                return Err(format!("{exit}: {:?}, expected {expected:?}", out.trim()));
            }
            Ok(())
        })();
        let removed = sandboxes
            .remove("pod")
            .map_err(|e| format!("remove sandbox: {e}"));
        checked.and(removed)
    }

    /// This program as the helper, as in [`runtime`].
    pub(crate) fn helper() -> Helper {
        Helper {
            program: std::env::current_exe().unwrap_or_else(|_| "/usr/bin/runtime-check".into()),
            args: vec!["runtime-init".to_owned()],
        }
    }

    /// A container's output to its CRI log (WBS 2.12): both streams, a line
    /// cut into entries, rotation with small files, and reading it back.
    fn logs(runtime: &Runtime) -> Result<(), String> {
        let path = Path::new(LOG);
        let (stdio, pipes) = log::pipes().map_err(|e| format!("pipes: {e}"))?;
        let mut container = runtime
            .create("logs", &config("logs", "chatty"), stdio)
            .map_err(|e| format!("create: {e}"))?;
        // No vault here: the output is only copied.
        let output = runtime
            .log_to(&mut container, pipes, path)
            .map_err(|e| format!("log_to: {e}"))?;
        let mut file = LogFile::open(path, LOG_ROTATION).map_err(|e| format!("open: {e}"))?;
        let copier = std::thread::spawn(move || output.copy(&mut file, |_| {}));
        runtime
            .start(&mut container)
            .map_err(|e| format!("start: {e}"))?;
        let exit = runtime
            .wait(&mut container)
            .map_err(|e| format!("wait: {e}"))?;
        let copied = copier
            .join()
            .map_err(|_| "the copier panicked".to_owned())?
            .map_err(|e| format!("copy: {e}"))?;
        finish(runtime, container)?;
        if exit != Exit::Code(0) || copied.dropped != 0 {
            return Err(format!("{exit:?}, {copied:?}"));
        }
        check_log_files(path)?;
        check_log_lines(path)
    }

    /// Four files of at most 64 KiB, every entry well formed, the long
    /// line in parts.
    fn check_log_files(path: &Path) -> Result<(), String> {
        let mut parts = 0;
        for n in 0..4 {
            let file = rotated(path, n);
            let bytes = fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            let Rotation::Size { max_size, .. } = LOG_ROTATION else {
                return Err("no rotation".to_owned());
            };
            if bytes.len() as u64 > max_size {
                return Err(format!("{} has {} bytes", file.display(), bytes.len()));
            }
            for raw in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                let entry =
                    entry::parse(raw).map_err(|e| format!("{}: {e}: {:?}", file.display(), raw))?;
                parts += usize::from(entry.partial);
            }
        }
        if rotated(path, 4).exists() {
            return Err("a fifth file was kept".to_owned());
        }
        // The long line in three entries, and the last line.
        if parts < 3 {
            return Err(format!("{parts} P entries"));
        }
        Ok(())
    }

    /// The numbered lines run on to the last without a gap (the first ones
    /// went with the oldest file), then the long line and the unfinished
    /// last one.
    fn check_log_lines(path: &Path) -> Result<(), String> {
        let lines = log::tail(path, None).map_err(|e| format!("tail: {e}"))?;
        let mut next: [Option<u32>; 2] = [None, None];
        let mut rest = Vec::new();
        for line in &lines {
            let text = String::from_utf8_lossy(&line.content);
            let (prefix, slot, step) = match line.stream {
                Stream::Stdout => ("out ", 0, 1),
                Stream::Stderr => ("err ", 1, ERR_EVERY),
            };
            let Some(n) = text
                .strip_prefix(prefix)
                .and_then(|n| n.parse::<u32>().ok())
            else {
                rest.push(line);
                continue;
            };
            if next[slot].is_some_and(|want| want != n) {
                return Err(format!("{text} after {:?}", next[slot]));
            }
            next[slot] = Some(n + step);
        }
        if next != [Some(CHATTY_LINES + 1), Some(CHATTY_LINES + ERR_EVERY)] {
            return Err(format!("numbered lines end before {next:?}"));
        }
        // Before them may be the end of a line whose start went with the
        // oldest file.
        let ending = rest.get(rest.len().saturating_sub(2)..).unwrap_or_default();
        let shape: Vec<(usize, bool, bool)> = ending
            .iter()
            .map(|l| (l.content.len(), l.partial, l.content == b"end"))
            .collect();
        if shape != [(LONG_LINE, false, false), (3, true, true)] {
            return Err(format!("last lines {shape:?}"));
        }
        // The copier drains stdout and stderr independently. A numbered
        // stderr line can follow the long stdout line in the merged log.
        let last = log::tail(path, Some(2)).map_err(|e| format!("tail 2: {e}"))?;
        let expected = &lines[lines.len().saturating_sub(2)..];
        if last.as_slice() != expected {
            let describe = |lines: &[log::Line]| {
                lines
                    .iter()
                    .map(|line| (line.stream, line.content.len(), line.partial))
                    .collect::<Vec<_>>()
            };
            return Err(format!(
                "tail of 2 differs: actual {:?}, expected {:?}",
                describe(&last),
                describe(expected),
            ));
        }
        Ok(())
    }

    /// What containers need of the kernel (WBS 2.2), with a child cgroup
    /// that has the controllers on.
    fn kernel_features() -> Result<(), String> {
        let root = Path::new(CGROUPS);
        let control: String = kernel::CHILD_CONTROLLERS
            .iter()
            .map(|c| format!("+{c} "))
            .collect();
        fs::write(root.join("cgroup.subtree_control"), control.trim_end())
            .map_err(|e| format!("turn on {control}: {e}"))?;
        let child = root.join("kernel-check");
        fs::create_dir_all(&child).map_err(|e| format!("{}: {e}", child.display()))?;
        let missing = kernel::missing(Path::new("/proc"), root, &child);
        let _ = fs::remove_dir(&child);
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!("missing: {}", missing.join(", ")))
        }
    }

    fn limited(id: &str, mode: &str, resources: Resources) -> Config {
        let mut config = config(id, mode);
        config.linux.resources = Some(resources);
        config
    }

    fn cgroup_file(id: &str, name: &str) -> String {
        fs::read_to_string(format!("{CGROUPS}/nok/{id}/{name}"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|e| format!("({e})"))
    }

    /// Controllers are on down to `nok/`, the limits are in the files,
    /// `update` changes them, and statistics read.
    fn cgroup_limits(runtime: &Runtime) -> Result<(), String> {
        let available = fs::read_to_string(format!("{CGROUPS}/cgroup.controllers"))
            .map_err(|e| e.to_string())?;
        for controller in ["cpuset", "cpu", "io", "memory", "hugetlb", "pids"] {
            if !available.split_whitespace().any(|c| c == controller) {
                return Err(format!("kernel lacks {controller}: {available:?}"));
            }
        }
        let id = "limits";
        let resources = Resources {
            memory: Some(Memory {
                limit: Some(32 << 20),
                swap: Some(32 << 20),
                ..Memory::default()
            }),
            cpu: Some(Cpu {
                shares: Some(1024),
                quota: Some(20_000),
                ..Cpu::default()
            }),
            pids: Some(Pids { limit: Some(8) }),
            ..Resources::default()
        };
        let mut container = runtime
            .create(id, &limited(id, "sleep", resources), Stdio::default())
            .map_err(|e| format!("create: {e}"))?;
        runtime
            .start(&mut container)
            .map_err(|e| format!("start: {e}"))?;
        std::thread::sleep(Duration::from_millis(200));
        let subtree = [
            fs::read_to_string(format!("{CGROUPS}/cgroup.subtree_control")).unwrap_or_default(),
            fs::read_to_string(format!("{CGROUPS}/nok/cgroup.subtree_control")).unwrap_or_default(),
        ];
        let files: Vec<String> = [
            "memory.max",
            "memory.oom.group",
            "cpu.max",
            "cpu.weight",
            "pids.max",
        ]
        .iter()
        .map(|name| cgroup_file(id, name))
        .collect();
        let update = runtime.update(
            &container,
            &Resources {
                pids: Some(Pids { limit: Some(16) }),
                ..Resources::default()
            },
        );
        let updated = cgroup_file(id, "pids.max");
        let stats = runtime.stats(&container);
        runtime
            .stop(&mut container, Duration::from_millis(100))
            .map_err(|e| format!("stop: {e}"))?;
        let oom = container.oom_killed();
        finish(runtime, container)?;

        for text in &subtree {
            let on: Vec<&str> = text.split_whitespace().collect();
            if !["cpuset", "cpu", "memory", "pids"]
                .iter()
                .all(|c| on.contains(c))
            {
                return Err(format!("subtree_control {subtree:?}"));
            }
        }
        if files != ["33554432", "1", "20000 100000", "100", "8"] {
            return Err(format!("files {files:?}"));
        }
        if update.is_err() || updated != "16" {
            return Err(format!("update {update:?}, pids.max {updated}"));
        }
        let stats = stats.map_err(|e| format!("stats: {e}"))?;
        if stats.memory.current == 0
            || stats.memory.limit != Some(32 << 20)
            || stats.pids.current != 1
            || stats.pids.limit != Some(16)
            || stats.memory_pressure.is_none()
            || oom
        {
            return Err(format!("stats {stats:?}, oom {oom}"));
        }
        Ok(())
    }

    /// Allocating past `memory.max` ends the container by OOM kill.
    fn oom_kill(runtime: &Runtime) -> Result<(), String> {
        let id = "hog";
        let resources = Resources {
            memory: Some(Memory {
                limit: Some(32 << 20),
                ..Memory::default()
            }),
            ..Resources::default()
        };
        let mut container = runtime
            .create(id, &limited(id, "hog", resources), Stdio::default())
            .map_err(|e| format!("create: {e}"))?;
        runtime
            .start(&mut container)
            .map_err(|e| format!("start: {e}"))?;
        let exit = runtime
            .wait(&mut container)
            .map_err(|e| format!("wait: {e}"))?;
        let oom = container.oom_killed();
        let events = cgroup_file(id, "memory.events");
        finish(runtime, container)?;
        if exit != Exit::Signal(9) || !oom {
            return Err(format!("{exit:?}, oom {oom}, memory.events {events:?}"));
        }
        Ok(())
    }

    /// One second of spinning under a 20% quota uses about 0.2 s of CPU.
    fn cpu_quota(runtime: &Runtime) -> Result<(), String> {
        let id = "spin";
        let resources = Resources {
            cpu: Some(Cpu {
                quota: Some(20_000),
                period: Some(100_000),
                ..Cpu::default()
            }),
            ..Resources::default()
        };
        let mut container = runtime
            .create(id, &limited(id, "spin", resources), Stdio::default())
            .map_err(|e| format!("create: {e}"))?;
        runtime
            .start(&mut container)
            .map_err(|e| format!("start: {e}"))?;
        let exit = runtime
            .wait(&mut container)
            .map_err(|e| format!("wait: {e}"))?;
        let stats = runtime.stats(&container);
        finish(runtime, container)?;
        let cpu = stats.map_err(|e| format!("stats: {e}"))?.cpu;
        if exit != Exit::Code(0)
            || !(100_000..=400_000).contains(&cpu.usage_usec)
            || cpu.nr_throttled == 0
        {
            return Err(format!("{exit:?}, {cpu:?}"));
        }
        Ok(())
    }

    /// Under `pids.max` 8, the container's init can start 7 more processes
    /// and fork then fails with EAGAIN.
    fn pids_limit(runtime: &Runtime) -> Result<(), String> {
        let id = "forks";
        let resources = Resources {
            pids: Some(Pids { limit: Some(8) }),
            ..Resources::default()
        };
        let (read, write) = pipe()?;
        let stdio = Stdio {
            stdin: None,
            stdout: Some(write),
            stderr: None,
        };
        let mut container = runtime
            .create(id, &limited(id, "forks", resources), stdio)
            .map_err(|e| format!("create: {e}"))?;
        runtime
            .start(&mut container)
            .map_err(|e| format!("start: {e}"))?;
        let exit = runtime
            .wait(&mut container)
            .map_err(|e| format!("wait: {e}"))?;
        let events = cgroup_file(id, "pids.events");
        let mut out = String::new();
        fs::File::from(read)
            .read_to_string(&mut out)
            .map_err(|e| e.to_string())?;
        finish(runtime, container)?;
        if exit != Exit::Code(0) || out.trim() != "forks=7 error=11" {
            return Err(format!("{exit:?}, {out:?}, pids.events {events:?}"));
        }
        Ok(())
    }

    /// Bad messages get an error, the socket keeps working, and nok-init
    /// closes every descriptor it was sent and did not keep.
    fn vault_misuse(client: &mut VaultClient) -> Result<(), String> {
        let garbage = client.raw(b"garbage", &[]).map_err(|e| e.to_string())?;
        let (reader, writer) = pipe()?;
        let put = proto::encode_request(77, &Request::Put { key: b"x".to_vec() });
        let too_many = client
            .raw(&put, &[writer.as_fd(); 17])
            .map_err(|e| e.to_string())?;
        drop(writer);
        let hello = client.hello().map_err(|e| e.to_string())?;
        rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK)
            .map_err(|e| e.to_string())?;
        let left_open = rustix::io::read(&reader, &mut [0u8; 1]) != Ok(0);
        let want = (
            Reply::Err(ErrorCode::Malformed),
            Reply::Err(ErrorCode::Fds),
            false,
        );
        if (garbage.clone(), too_many.clone(), left_open) != want || hello.keys != 0 {
            return Err(format!(
                "{garbage:?} {too_many:?} {hello:?}, a copy left open: {left_open}"
            ));
        }
        Ok(())
    }

    /// Starts a container whose output pipe is in the vault, notes it, and
    /// kills this process. nok-init restarts it for [`vault_after_restart`].
    fn vault_before_kill(
        runtime: &Runtime,
        client: &mut VaultClient,
        failed: usize,
    ) -> Result<(), String> {
        let id = "kept";
        let (read, write) = pipe()?;
        let stdio = Stdio {
            stdin: None,
            stdout: Some(write),
            stderr: None,
        };
        let mut container = runtime
            .create(id, &config(id, "late"), stdio)
            .map_err(|e| format!("create: {e}"))?;
        runtime
            .start(&mut container)
            .map_err(|e| format!("start: {e}"))?;
        let pid = container.pid().as_raw_nonzero().get().unsigned_abs();
        let start = proc_stat::read_start_time(pid).ok_or("no start time")?;
        client
            .put(KEY, &[read.as_fd()])
            .map_err(|e| format!("put: {e}"))?;
        fs::write(KEPT, format!("{pid} {start}")).map_err(|e| e.to_string())?;
        fs::write(PHASE, failed.to_string()).map_err(|e| e.to_string())?;
        println!("runtime-check: vault before kill ok");
        rustix::process::kill_process(rustix::process::getpid(), Signal::KILL)
            .map_err(|e| format!("kill: {e}"))
    }

    /// Gets back the exit code and the pipe of the container the first run
    /// left behind, with what it wrote while no one read.
    fn vault_after_restart() -> Result<(), String> {
        let mut client = match VaultClient::from_env() {
            Ok(Some(client)) => client,
            other => return Err(format!("no vault socket: {other:?}")),
        };
        let kept = fs::read_to_string(KEPT).map_err(|e| e.to_string())?;
        let mut words = kept.split_whitespace().map(str::parse::<u64>);
        let (Some(Ok(pid)), Some(Ok(start_time))) = (words.next(), words.next()) else {
            return Err(format!("bad {KEPT}: {kept:?}"));
        };
        let process = ProcessId {
            pid: u32::try_from(pid).map_err(|e| e.to_string())?,
            start_time,
        };
        let hello = client.hello().map_err(|e| e.to_string())?;
        // The container ends shortly after the first run died.
        let deadline = Instant::now() + Duration::from_secs(10);
        let (record, all) = loop {
            let all = client.exits().map_err(|e| format!("exits: {e}"))?;
            if let Some(r) = all.iter().find(|r| r.process == process) {
                break (*r, all);
            }
            if Instant::now() > deadline {
                return Err(format!("no exit record for {process:?} in {all:?}"));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let entries = client.list().map_err(|e| format!("list: {e}"))?;
        let mut output = String::new();
        for entry in entries.into_iter().filter(|e| e.key == KEY) {
            for fd in entry.fds {
                fs::File::from(fd)
                    .read_to_string(&mut output)
                    .map_err(|e| e.to_string())?;
            }
        }
        let processes: Vec<ProcessId> = all.iter().map(|r| r.process).collect();
        client
            .ack_exits(&processes)
            .map_err(|e| format!("ack: {e}"))?;
        let again = client.exits().map_err(|e| format!("exits: {e}"))?;
        client.remove(KEY).map_err(|e| format!("remove: {e}"))?;
        let after = client.hello().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(Path::new(STATE).join("kept"));
        let _ = fs::remove_dir(Path::new(CGROUPS).join("nok/kept"));
        let ok = hello.keys == 1
            && record.ended == Ended::Code(7)
            && output == "after\n"
            && !again.iter().any(|r| r.process == process)
            && after.keys == 0;
        if !ok {
            return Err(format!(
                "{hello:?} {record:?} output {output:?}, after ack {again:?}, {after:?}"
            ));
        }
        Ok(())
    }

    fn prepare() -> Result<(), String> {
        rustix::process::set_child_subreaper(Some(rustix::process::getpid()))
            .map_err(|e| format!("subreaper: {e}"))?;
        for dir in ["bin", "home"] {
            fs::create_dir_all(Path::new(ROOTFS).join(dir)).map_err(|e| e.to_string())?;
        }
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let copy = Path::new(ROOTFS).join("bin/check");
        fs::copy(&me, &copy).map_err(|e| format!("copy {}: {e}", me.display()))?;
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
    }

    pub(crate) fn config(id: &str, mode: &str) -> Config {
        Config {
            oci_version: OCI_VERSION.to_owned(),
            process: Process {
                args: vec!["check".to_owned(), "payload".to_owned(), mode.to_owned()],
                env: vec!["PATH=/bin".to_owned()],
                cwd: "/home".to_owned(),
                user: User {
                    uid: 1000,
                    gid: 1000,
                    additional_gids: vec![2000],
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
            mounts: vec![
                Mount {
                    destination: "/proc".to_owned(),
                    typ: Some("proc".to_owned()),
                    source: Some("proc".to_owned()),
                    options: ["nosuid", "noexec", "nodev"].map(str::to_owned).to_vec(),
                },
                Mount {
                    destination: "/tmp".to_owned(),
                    typ: Some("tmpfs".to_owned()),
                    source: Some("tmpfs".to_owned()),
                    options: ["nosuid", "nodev", "mode=1777"].map(str::to_owned).to_vec(),
                },
            ],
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

    fn pipe() -> Result<(OwnedFd, OwnedFd), String> {
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(|e| e.to_string())
    }

    /// Checks that the container's directory and cgroup are gone.
    fn gone(id: &str) -> Result<(), String> {
        for path in [format!("{STATE}/{id}"), format!("{CGROUPS}/nok/{id}")] {
            if Path::new(&path).exists() {
                return Err(format!("{path} is still there"));
            }
        }
        Ok(())
    }

    pub(crate) fn finish(runtime: &Runtime, container: Container) -> Result<(), String> {
        let id = container.id().to_owned();
        runtime
            .delete(container)
            .map_err(|e| format!("delete: {e}"))?;
        gone(&id)
    }

    /// Runs `mode` to the end and returns its exit and standard output.
    fn run(
        runtime: &Runtime,
        id: &str,
        mode: &str,
        input: Option<OwnedFd>,
    ) -> Result<(Exit, String), String> {
        run_with(runtime, id, &config(id, mode), input)
    }

    /// Runs `config` to the end and returns its exit and standard output.
    fn run_with(
        runtime: &Runtime,
        id: &str,
        config: &Config,
        input: Option<OwnedFd>,
    ) -> Result<(Exit, String), String> {
        let (read, write) = pipe()?;
        let stdio = Stdio {
            stdin: input,
            stdout: Some(write),
            stderr: None,
        };
        let mut container = runtime
            .create(id, config, stdio)
            .map_err(|e| format!("create: {e}"))?;
        runtime
            .start(&mut container)
            .map_err(|e| format!("start: {e}"))?;
        let exit = runtime
            .wait(&mut container)
            .map_err(|e| format!("wait: {e}"))?;
        let mut out = String::new();
        fs::File::from(read)
            .read_to_string(&mut out)
            .map_err(|e| e.to_string())?;
        finish(runtime, container)?;
        Ok((exit, out))
    }

    /// `config` with the defaults nokd gives (WBS 2.10, #74): containerd's
    /// capabilities, no_new_privs, RuntimeDefault seccomp, masked and
    /// read-only paths; running as `uid`.
    fn secured(id: &str, uid: u32) -> Result<Config, String> {
        let mut config = config(id, "secure");
        config.process.user = User {
            uid,
            gid: uid,
            additional_gids: Vec::new(),
        };
        let caps = Capabilities::default_set();
        let arch = seccomp::Arch::NATIVE.ok_or("no seccomp architecture")?;
        config.linux.seccomp = Some(seccomp::runtime_default(&caps, arch));
        config.process.capabilities = Some(caps);
        config.process.no_new_privileges = true;
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        config.linux.masked_paths = masked_paths(cpus);
        config.linux.readonly_paths = DEFAULT_READONLY_PATHS.map(str::to_owned).to_vec();
        config.validate().map_err(|e| e.to_string())?;
        Ok(config)
    }

    /// The `secure` payload's report for `uid`: seccomp with two filters,
    /// no_new_privs, the 14 capabilities only for root, AF_ALG and mount
    /// refused by seccomp (EPERM), /proc/interrupts and /proc/acpi empty,
    /// /proc/sys read-only (root) or not writable (others), threads and
    /// fork+exec working.
    fn secure_expected(uid: u32) -> String {
        let (eff, sysctl) = if uid == 0 {
            ("00000000a80425fb", 30)
        } else {
            ("0000000000000000", 13)
        };
        format!(
            "seccomp=2 filters=2 nnp=1 eff={eff} prm={eff} inh=0000000000000000 \
             bnd=00000000a80425fb amb=0000000000000000 alg=1 mount=1 \
             interrupts=0 acpi=0 sysctl={sysctl} thread=ok fork=7"
        )
    }

    fn security(runtime: &Runtime, uid: u32) -> Result<(), String> {
        let id = format!("secure-{uid}");
        let (exit, out) = run_with(runtime, &id, &secured(&id, uid)?, None)?;
        let want = secure_expected(uid);
        if exit != Exit::Code(0) || out.trim() != want {
            return Err(format!("{exit:?}, got {:?}, want {want:?}", out.trim()));
        }
        Ok(())
    }

    fn inspect(runtime: &Runtime) -> Result<(), String> {
        let (exit, out) = run(runtime, "inspect", "inspect", None)?;
        let out = out.trim();
        if exit != Exit::Code(0) || out != EXPECTED {
            return Err(format!("{exit:?}, got {out:?}, want {EXPECTED:?}"));
        }
        Ok(())
    }

    fn exit_code(runtime: &Runtime) -> Result<(), String> {
        let (exit, _) = run(runtime, "exit7", "exit7", None)?;
        if exit != Exit::Code(7) {
            return Err(format!("{exit:?}"));
        }
        Ok(())
    }

    fn stdin(runtime: &Runtime) -> Result<(), String> {
        let (read, write) = pipe()?;
        fs::File::from(write)
            .write_all(b"hello\n")
            .map_err(|e| e.to_string())?;
        let (exit, out) = run(runtime, "stdin", "echo", Some(read))?;
        if exit != Exit::Code(0) || out.trim() != "got hello" {
            return Err(format!("{exit:?}, {out:?}"));
        }
        Ok(())
    }

    fn stop(runtime: &Runtime) -> Result<(), String> {
        let id = "sleeper";
        let mut container = runtime
            .create(id, &config(id, "sleep"), Stdio::default())
            .map_err(|e| format!("create: {e}"))?;
        let created = runtime.status(&container);
        runtime
            .start(&mut container)
            .map_err(|e| format!("start: {e}"))?;
        std::thread::sleep(Duration::from_millis(200));
        let running = runtime.status(&container);
        let started = Instant::now();
        // PID 1 of its namespace without a handler ignores SIGTERM.
        let exit = runtime
            .stop(&mut container, Duration::from_secs(1))
            .map_err(|e| format!("stop: {e}"))?;
        let took = started.elapsed();
        let stopped = runtime.status(&container);
        finish(runtime, container)?;
        let want = (
            Status::Created,
            Status::Running,
            Exit::Signal(9),
            Status::Stopped,
        );
        if (created, running, exit, stopped) != want || took < Duration::from_secs(1) {
            return Err(format!(
                "{created:?} {running:?} {exit:?} {stopped:?} after {took:?}"
            ));
        }
        Ok(())
    }

    fn kill_before_start(runtime: &Runtime) -> Result<(), String> {
        let id = "never";
        let mut container = runtime
            .create(id, &config(id, "exit7"), Stdio::default())
            .map_err(|e| format!("create: {e}"))?;
        runtime
            .kill(&container, Signal::KILL)
            .map_err(|e| format!("kill: {e}"))?;
        let exit = runtime
            .wait(&mut container)
            .map_err(|e| format!("wait: {e}"))?;
        let start = runtime.start(&mut container);
        finish(runtime, container)?;
        match (exit, start) {
            (Exit::Signal(9), Err(Error::Ended(_))) => Ok(()),
            (exit, start) => Err(format!("{exit:?}, start after kill: {start:?}")),
        }
    }

    fn setup_error(runtime: &Runtime) -> Result<(), String> {
        let id = "missing";
        let mut config = config(id, "exit7");
        config.process.args[0] = "/bin/missing".to_owned();
        match runtime.create(id, &config, Stdio::default()) {
            Err(Error::Setup(why)) if why.contains("executable not found: /bin/missing") => {
                gone(id)
            }
            Err(e) => Err(format!("wrong error: {e}")),
            Ok(_) => Err("created".to_owned()),
        }
    }

    fn exists(runtime: &Runtime) -> Result<(), String> {
        let id = "twice";
        let mut first = runtime
            .create(id, &config(id, "exit7"), Stdio::default())
            .map_err(|e| format!("create: {e}"))?;
        let second = runtime.create(id, &config(id, "exit7"), Stdio::default());
        runtime
            .start(&mut first)
            .map_err(|e| format!("start: {e}"))?;
        runtime.wait(&mut first).map_err(|e| format!("wait: {e}"))?;
        finish(runtime, first)?;
        match second {
            Err(Error::Exists(_)) => Ok(()),
            other => Err(format!("second create: {other:?}")),
        }
    }

    fn receive_start_term() -> Result<i32, Box<dyn std::error::Error>> {
        use nix::sys::signal::{SigSet, Signal};
        use nix::sys::signalfd::{SfdFlags, SignalFd};
        use rustix::process::{Pid, getpid};

        if getpid() != Pid::INIT {
            return Err("expected fixture PID 1".into());
        }
        let until = Instant::now() + Duration::from_secs(5);
        while !Path::new("/tmp/stop-start-arm").try_exists()? {
            if Instant::now() >= until {
                return Err("TERM receiver was never released".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut mask = SigSet::empty();
        mask.add(Signal::SIGTERM);
        mask.thread_block()?;
        let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC)?;
        let received = signals.read_signal()?.ok_or("missing TERM")?;
        if received.ssi_signo != Signal::SIGTERM as u32 {
            return Err(format!("received unexpected signal {}", received.ssi_signo).into());
        }
        Ok(42)
    }

    fn probe_read_only_mounts(mode: &str) -> Result<(), Box<dyn std::error::Error>> {
        fn probe(dir: &str, seed: &[u8], name: &str) -> io::Result<&'static str> {
            let dir = Path::new(dir);
            if fs::read(dir.join("from-host"))? != seed {
                return Err(io::Error::other(format!(
                    "unexpected seed in {}",
                    dir.display()
                )));
            }
            match fs::write(dir.join(name), name.as_bytes()) {
                Ok(()) => Ok("writable"),
                Err(error)
                    if error.raw_os_error() == Some(rustix::io::Errno::ROFS.raw_os_error()) =>
                {
                    Ok("EROFS")
                }
                Err(error) => Err(error),
            }
        }

        let root = probe("/rro-check", b"host root", mode)?;
        let nested = probe("/rro-check/nested", b"host tmpfs", mode)?;
        println!("root={root} nested={nested}");
        Ok(())
    }

    fn write_block_io_probe() -> io::Result<()> {
        use rustix::fs::{Mode, OFlags, open};

        #[repr(C, align(4096))]
        struct Block([u8; 4096]);

        // Aligned O_DIRECT writes reach the ext4 backing device from this
        // process rather than depending on buffered writeback attribution.
        let fd = open(
            "/tmp/nok-metrics-io",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::DIRECT,
            Mode::RUSR | Mode::WUSR,
        )?;
        let mut file = fs::File::from(fd);
        let block = Block([0x5a; 4096]);
        for _ in 0..64 {
            file.write_all(&block.0)?;
        }
        file.sync_all()
    }

    /// Inside the container.
    fn payload(mode: &str) -> i32 {
        match mode {
            "inspect" => {
                println!("{}", describe());
                0
            }
            "exec-inspect" => super::exec::inspect(),
            "metrics-idle" => match std::net::UdpSocket::bind(("127.0.0.1", 0)) {
                Ok(socket) => {
                    std::thread::sleep(Duration::from_secs(60));
                    drop(socket);
                    0
                }
                Err(error) => {
                    eprintln!("metrics socket: {error}");
                    1
                }
            },
            "metrics-io-write" => match write_block_io_probe() {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{mode}: {error}");
                    1
                }
            },
            "metrics-write" | "metrics-unlink" => {
                const PATH: &str = "/tmp/nok-metrics-usage";
                let result = if mode == "metrics-write" {
                    use std::io::Write as _;
                    fs::File::create(PATH).and_then(|mut file| {
                        file.write_all(&[0x5a; 64 * 1024])?;
                        file.sync_all()
                    })
                } else {
                    fs::remove_file(PATH)
                };
                match result {
                    Ok(()) => 0,
                    Err(error) => {
                        eprintln!("{mode}: {error}");
                        1
                    }
                }
            }
            "rro-probe" | "ro-probe" => match probe_read_only_mounts(mode) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{mode}: {error}");
                    1
                }
            },
            "groups" => match fs::read_to_string("/proc/self/status") {
                Ok(status) => {
                    for line in status.lines().filter(|line| {
                        ["Uid:", "Gid:", "Groups:"]
                            .into_iter()
                            .any(|field| line.starts_with(field))
                    }) {
                        println!("{line}");
                    }
                    0
                }
                Err(error) => {
                    eprintln!("groups payload: {error}");
                    1
                }
            },
            "apparmor-probe" | "apparmor-wait" => {
                let label = fs::read_to_string("/proc/self/attr/apparmor/current")
                    .expect("probe AppArmor label");
                let path = Path::new("/tmp/nok-aa-probe");
                let access = match fs::write(path, b"nok-aa") {
                    Ok(()) if fs::read(path).as_deref().ok() == Some(b"nok-aa") => "allowed",
                    Err(error)
                        if error.kind() == io::ErrorKind::PermissionDenied && !path.exists() =>
                    {
                        "denied"
                    }
                    result => panic!("unexpected AppArmor probe write result: {result:?}"),
                };
                assert!(!Path::new("/sys/kernel/security/apparmor/.load").exists());
                assert!(!Path::new("/host-kernel/security/apparmor/.load").exists());
                println!(
                    "apparmor-probe: {} {access} securityfs-hidden",
                    label.trim()
                );
                if mode == "apparmor-wait" {
                    std::thread::sleep(Duration::from_secs(60));
                }
                if access == "denied" { 3 } else { 0 }
            }
            "exit7" => 7,
            "echo" => {
                let mut line = String::new();
                let _ = io::stdin().lock().read_line(&mut line);
                println!("got {}", line.trim());
                0
            }
            "rro-idle" => {
                // Stay alive through the encompassing CRI fixture's 90-second deadline.
                std::thread::sleep(Duration::from_secs(120));
                0
            }
            "sleep" | "groups-init" => {
                if mode == "groups-init" {
                    println!("groups ready");
                }
                std::thread::sleep(Duration::from_secs(60));
                0
            }
            "stop-start" => match receive_start_term() {
                Ok(code) => code,
                Err(error) => {
                    eprintln!("stop-start payload: {error}");
                    1
                }
            },
            "reopen-log" => {
                for (number, label) in ["before", "failed", "after", "recovered"]
                    .iter()
                    .enumerate()
                {
                    if number != 0 {
                        let next = format!("/tmp/reopen-{number}");
                        while !Path::new(&next).exists() {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                    io::stdout()
                        .lock()
                        .write_all(format!("{label}-out\n").as_bytes())
                        .unwrap();
                    io::stderr()
                        .lock()
                        .write_all(format!("{label}-err\n").as_bytes())
                        .unwrap();
                }
                std::thread::sleep(Duration::from_secs(60));
                0
            }
            // Writes once the checker that made it is gone (WBS 2.3).
            "late" => {
                std::thread::sleep(Duration::from_millis(300));
                println!("after");
                7
            }
            // Touches 1 MiB at a time until the OOM killer ends it.
            "hog" => {
                let mut kept = Vec::new();
                for _ in 0..256 {
                    kept.push(vec![1u8; 1 << 20]);
                }
                println!("{}", kept.len());
                0
            }
            "spin" => {
                let started = Instant::now();
                let mut n = 0u64;
                while started.elapsed() < Duration::from_secs(1) {
                    n = std::hint::black_box(n.wrapping_add(1));
                }
                0
            }
            // Starts sleepers until fork fails; reports how many and why.
            "forks" => {
                let mut children = Vec::new();
                let error = loop {
                    if children.len() == 32 {
                        break 0;
                    }
                    match std::process::Command::new("/proc/self/exe")
                        .args(["payload", "sleep"])
                        .spawn()
                    {
                        Ok(child) => children.push(child),
                        Err(e) => break e.raw_os_error().unwrap_or(-1),
                    }
                };
                println!("forks={} error={error}", children.len());
                0
            }
            "secure" => {
                println!("{}", secure_report());
                0
            }
            "chatty" => chatty(),
            // The host name and the namespaces this process is in (WBS 3.8).
            "namespaces" => {
                use std::os::unix::fs::MetadataExt;
                let uname = rustix::system::uname();
                let mut line = format!("host={}", uname.nodename().to_string_lossy());
                for kind in ["net", "ipc", "uts"] {
                    let inode =
                        fs::metadata(format!("/proc/self/ns/{kind}")).map_or(0, |m| m.ino());
                    line.push_str(&format!(" {kind}={inode}"));
                }
                println!("{line}");
                0
            }
            _ => 2,
        }
    }

    /// The output of the `logs` check: see [`CHATTY_LINES`].
    fn chatty() -> i32 {
        let mut out = io::stdout().lock();
        let mut err = io::stderr().lock();
        for n in 1..=CHATTY_LINES {
            if writeln!(out, "out {n:05}").is_err() {
                return 3;
            }
            if n % ERR_EVERY == 0 && (out.flush().is_err() || writeln!(err, "err {n:05}").is_err())
            {
                return 3;
            }
        }
        let long = "x".repeat(LONG_LINE);
        if writeln!(out, "{long}").is_err() || write!(out, "end").is_err() || out.flush().is_err() {
            return 3;
        }
        0
    }

    /// What the container sees of its security settings (WBS 2.10).
    fn secure_report() -> String {
        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let field = |name: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .map_or("?", str::trim)
                .to_owned()
        };
        let errno = |r: rustix::io::Result<()>| match r {
            Ok(()) => 0,
            Err(e) => e.raw_os_error(),
        };
        let alg = errno(
            rustix::net::socket(
                // AF_ALG.
                rustix::net::AddressFamily::from_raw(38),
                rustix::net::SocketType::SEQPACKET,
                None,
            )
            .map(drop),
        );
        let mount = errno(rustix::mount::mount(
            "tmpfs",
            "/tmp",
            "tmpfs",
            rustix::mount::MountFlags::empty(),
            None,
        ));
        let interrupts = fs::read("/proc/interrupts").map_or(-1, |b| b.len() as i64);
        let acpi = fs::read_dir("/proc/acpi").map_or(-1, |d| d.count() as i64);
        let sysctl = match fs::OpenOptions::new()
            .write(true)
            .open("/proc/sys/kernel/hostname")
        {
            Ok(_) => 0,
            Err(e) => e.raw_os_error().unwrap_or(-1),
        };
        let thread = std::thread::spawn(|| "ok").join().unwrap_or("panicked");
        let fork = std::process::Command::new("/proc/self/exe")
            .args(["payload", "exit7"])
            .status()
            .map_or(-1, |s| s.code().unwrap_or(-2));
        format!(
            "seccomp={} filters={} nnp={} eff={} prm={} inh={} bnd={} amb={} alg={alg} \
             mount={mount} interrupts={interrupts} acpi={acpi} sysctl={sysctl} \
             thread={thread} fork={fork}",
            field("Seccomp:"),
            field("Seccomp_filters:"),
            field("NoNewPrivs:"),
            field("CapEff:"),
            field("CapPrm:"),
            field("CapInh:"),
            field("CapBnd:"),
            field("CapAmb:"),
        )
    }

    fn describe() -> String {
        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let field = |name: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .map(|v| v.split_whitespace().next().unwrap_or("").to_owned())
                .unwrap_or_default()
        };
        let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        // The kernel adds a fallback device to every network namespace for
        // each tunnel type it has (sit0 with IPv6); only real devices count.
        let net: Vec<String> = fs::read_to_string("/proc/net/dev")
            .unwrap_or_default()
            .lines()
            .skip(2)
            .filter_map(|l| l.split(':').next().map(|n| n.trim().to_owned()))
            .filter(|name| !TUNNEL_FALLBACKS.contains(&name.as_str()))
            .collect();
        let root = match fs::File::create("/probe") {
            Ok(_) => "rw".to_owned(),
            Err(e) if e.raw_os_error() == Some(30) => "ro".to_owned(),
            Err(e) => e.to_string(),
        };
        let proc_ok = if fs::read_to_string("/proc/self/stat").is_ok() {
            "ok"
        } else {
            "missing"
        };
        let dev_ok = match fs::metadata("/dev/null") {
            Ok(m) if m.file_type().is_char_device() => "ok",
            _ => "missing",
        };
        let cwd = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        // Open descriptors, without the one reading the list: the checker
        // holds the vault socket without close-on-exec, so this shows that the
        // container init hides it (WBS 2.3).
        let mut fds: Vec<u32> = fs::read_dir("/proc/self/fd")
            .map(|dir| {
                dir.flatten()
                    .filter(|e| {
                        fs::read_link(e.path())
                            .is_ok_and(|to| !to.to_string_lossy().ends_with("/fd"))
                    })
                    .filter_map(|e| e.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        fds.sort_unstable();
        let fds: Vec<String> = fds.iter().map(u32::to_string).collect();
        format!(
            "pid={} host={} uid={} gid={} groups={} net={} root={root} proc={proc_ok} dev={dev_ok} cwd={cwd} fds={}",
            std::process::id(),
            hostname.trim(),
            field("Uid:"),
            field("Gid:"),
            field("Groups:"),
            net.join(","),
            fds.join(","),
        )
    }
}
